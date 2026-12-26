#!/usr/bin/env bash
# Fast parallel single-machine verification runner for Ferryx (Linux/macOS).
# Applies the exact same compile-time and test-parallelism optimizations as farm-test:
#   - CI debug=0 + codegen-units=256 profile (unless --dev-debug) + clang/mold linker on Linux
#   - Shared sccache (respecting the host's RUSTC_WRAPPER)
#   - Multi-worker Vitest (`ui/vitest.config.ts`)
#   - Process-per-test cargo-nextest via `scripts/lib/cargo-test-run.sh` across all cores
#   - Single compile + concurrent isolated shards for `src-tauri` lib and integration tests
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
      sed -n '2,12p' "$0"
      exit 0 ;;
    *) echo "test-local: unknown option $1" >&2; exit 2 ;;
  esac
done

CPUS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 4)
if [ -z "$JOBS" ]; then
  JOBS=$(( CPUS > 8 ? 8 : CPUS ))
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

if want fmt; then
  run_stage fmt bash -c 'printf "%s\n" src-tauri/Cargo.toml crates/*/Cargo.toml | xargs -P "${FERRYX_FMT_JOBS:-8}" -I{} sh -c '\''cargo fmt --manifest-path "$1" --all -- --check || { echo "fmt failed: $1" >&2; exit 1; }'\'' _ {}'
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

if want check; then
  run_stage check cargo check --locked --manifest-path src-tauri/Cargo.toml
fi

if want clippy; then
  run_stage clippy cargo clippy --locked --manifest-path src-tauri/Cargo.toml --all-targets --all-features
fi

if want crates; then
  run_stage crates bash -c '
    set -euo pipefail
    crates=$(bun -e '\''
      import { readFileSync } from "node:fs";
      import { NOT_ON_LINUX, testedCrates, treeFiles } from "./scripts/crate-policy.mjs";
      for (const m of testedCrates(treeFiles("."), f => readFileSync(f, "utf8"))) {
        if (!NOT_ON_LINUX[m]) console.log(m);
      }
    '\'')
    batch=$(printf "%s\n" "$crates" | bun scripts/lib/crate-features.mjs --batch)
    while read -r m f; do
      [ -n "$m" ] || continue
      lock="${m%Cargo.toml}Cargo.lock"
      lock_flag=""
      [ -f "$lock" ] && lock_flag="--locked"
      echo "-- crate: $m $f"
      if [ "$m" = "crates/ferryx-rd/Cargo.toml" ] && command -v wireplumber >/dev/null 2>&1; then
        bash crates/ferryx-rd/ferryx-rd-host/tests/support/with-pipewire.sh \
          bash scripts/lib/cargo-test-run.sh $lock_flag --manifest-path "$m" $f
      else
        bash scripts/lib/cargo-test-run.sh $lock_flag --manifest-path "$m" $f
      fi
      if [ "$m" = "crates/ferryx-rd/Cargo.toml" ]; then
        bash scripts/lib/cargo-test-run.sh --manifest-path crates/ferryx-rd/ferryx-rd-app/Cargo.toml --features agent --lib dispatch_contract
      fi
    done <<< "$batch"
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

echo "== test-local: ALL SELECTED STAGES PASSED in $((SECONDS - total_start))s =="
