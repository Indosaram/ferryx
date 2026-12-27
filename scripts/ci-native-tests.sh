#!/usr/bin/env bash
# One target/skip list for compilation and execution; never let diagnostic staging
# silently change which assertions run.
# macOS system Bash 3 treats empty arrays as unset under nounset.
set -eo pipefail
mode_flags=()
case "${1:-}" in
  compile) mode_flags=(--no-run) ;;
  run) ;;
  *) echo "usage: $0 compile|run" >&2; exit 2 ;;
esac
TEST_SUITE=${TEST_SUITE:-full}
case "$TEST_SUITE" in full|integration) ;; *) echo "invalid TEST_SUITE" >&2; exit 2 ;; esac

# Preserve the existing renderer (real GPU) and omo CLI exclusions.
if [ "$TEST_SUITE" = "full" ]; then
  cargo test "${mode_flags[@]}" --manifest-path src-tauri/Cargo.toml \
    --target aarch64-apple-darwin \
    --no-fail-fast \
    --lib \
    -- --test-threads=1 \
    --skip native_terminal::renderer:: \
    --skip terminal::tests::test_spawn_startup_command_omo
else
  echo "TEST_SUITE=integration: library target skipped"
fi

# Consolidated integration binary (`src-tauri/tests/integration.rs`): links ferryx_lib ONCE
# instead of 22 times while running the exact same 22 integration suites by module prefix.
cargo test "${mode_flags[@]}" --manifest-path src-tauri/Cargo.toml \
  --target aarch64-apple-darwin \
  --no-fail-fast \
  --test integration \
  -- --test-threads=1 \
  backend_hardening:: \
  daemon_handover_contract:: \
  daemon_handover_transfer_contract:: \
  daemon_persistence_contract:: \
  e2e_agent_workflow:: \
  ghostty_build_contract:: \
  ghostty_build_info_ffi:: \
  ipc_hardening_contract:: \
  native_terminal_capability_contract:: \
  native_terminal_child_surface_contract:: \
  native_terminal_composition_contract:: \
  native_terminal_engine_contract:: \
  native_terminal_input_boundary_contract:: \
  native_terminal_surface_host_contract:: \
  native_terminal_wayland_subsurface_contract:: \
  notification_seam_e2e:: \
  platform_build_contract:: \
  rorca_native_contract:: \
  session_persistence_integration:: \
  updater_config_contract:: \
  updater_endpoint_contract:: \
  worktree_safety::

# shellcheck source=lib/split-crates.sh
. "$(cd "$(dirname "$0")" && pwd)/lib/split-crates.sh"
repo_root=$(cd "$(dirname "$0")/.." && pwd)
split_list=$(fx_split_crates_list "$repo_root")
split_runs=""
if [ -n "$split_list" ]; then
  if grep -q -- '--batch' "$repo_root/scripts/lib/crate-features.mjs" 2>/dev/null; then
    split_runs=$(cd "$repo_root" && bun scripts/lib/crate-features.mjs --batch <<< "$split_list")
  else
    while IFS= read -r split_manifest; do
      [ -n "$split_manifest" ] || continue
      features=$(cd "$repo_root" && bun scripts/lib/crate-features.mjs "$split_manifest")
      split_runs="${split_runs}${split_runs:+$'\n'}${split_manifest}${features:+ $features}"
    done <<< "$split_list"
  fi
fi
while read -r split_manifest features; do
  [ -n "$split_manifest" ] || continue
  if [ "$TEST_SUITE" = "full" ]; then
    cargo test "${mode_flags[@]}" --manifest-path "$split_manifest" $features \
      --target aarch64-apple-darwin \
      --no-fail-fast
  elif [ -d "$(dirname "$split_manifest")/tests" ]; then
    cargo test "${mode_flags[@]}" --manifest-path "$split_manifest" $features \
      --target aarch64-apple-darwin \
      --no-fail-fast \
      --test '*'
  fi
done <<< "$split_runs"
