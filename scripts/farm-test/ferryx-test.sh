#!/usr/bin/env bash
# Ferryx verification recipe: sets up toolchain/deps and shared sccache, then runs one
# cargo/ui/policy command (BF_CMD). Invoked by .github/workflows/farm-test.yml.
# Note: use farm-test for checks and filtered tests; unfiltered src-tauri --lib tests
# peak above 15 GB RAM and exceed ubuntu-latest capacity (run 50898760530, 61m runner loss).
set -euo pipefail
# shellcheck source=lib.sh
source "$(cd "$(dirname "$0")" && pwd)/lib.sh"
# shellcheck source=../lib/gate-preflight.sh
source "$(cd "$(dirname "$0")/.." && pwd)/lib/gate-preflight.sh"

case "${BF_CMD:-}" in
  *"FERRYX_NO_PREFLIGHT=1"*|*"FERRYX_PREFLIGHT=0"*) export FERRYX_NO_PREFLIGHT=1 ;;
esac

diag() {
  echo "== farm-test diag: $1"; free -m 2>/dev/null || true; df -h / /mnt 2>/dev/null || true
  { as_root dmesg 2>/dev/null || true; } | grep -iE 'oom|killed process' | tail -5 || true
}
trap 'diag TERM; exit 143' TERM

# Classify BF_CMD so lightweight jobs (ui, policy, fmt, pure-Rust ferryx-hub) skip heavy
# Linux GUI/media apt installs, Zig/Ghostty prefetch, and 18 GB swap provisioning.
bf_mode=full
case "${BF_CMD:-}" in
  *"cargo check"*|*"cargo test"*|*"cargo clippy"*|*"cargo build"*|*"cargo nextest"*|*cargo-test-run.sh*|*test-fleet/shard.mjs*|*gridFrameSeam*)
    # Single-crate pure-Rust ferryx-hub needs only clang+mold+nextest+bun (no WebKit/PipeWire/FFmpeg/Zig).
    case "${BF_CMD:-}" in
      *"crates/ferryx-hub/Cargo.toml"*)
        case "${BF_CMD:-}" in
          *"src-tauri"*|*"crates/ferryx-rd"*|*"crates/ferryx-native"*|*"crates/ferryx-daemon"*|*"crates/ferryx-terminal"*|*"crates/ferryx-cli"*|*"crates/ferryx-browser"*|*"crates/ferryx-ssh"*|*fleet_job*)
            bf_mode=full ;;
          *)
            bf_mode=pure-rust ;;
        esac ;;
    esac ;;
  *"cargo fmt"*)
    bf_mode=fmt ;;
  *)
    bf_mode=js ;;
esac

if [ "$bf_mode" = full ] && [ -n "${GITHUB_ACTIONS:-}" ] && [ "$(os)" = linux ] && ! swapon --show 2>/dev/null | grep -q /bf-swap; then
  # Hosted runners leave ~14 GB free on / and the ferryx test target outgrows it, and the
  # 7 GB of RAM is tight while linking the lib test binary: drop unused preinstalled SDKs,
  # then add swap. The ferryx lib test rustc alone peaks above 15 GB (OOM-killed at 7 GB RAM
  # + 9 GB swap, 2026-12-10).
  as_root rm -rf /usr/local/lib/android /usr/share/dotnet /opt/ghc /usr/local/.ghcup \
    /opt/hostedtoolcache/CodeQL /usr/local/share/powershell /usr/local/share/swift /usr/local/julia* || true
  as_root fallocate -l 18G /bf-swap && as_root chmod 600 /bf-swap \
    && as_root mkswap /bf-swap >/dev/null && as_root swapon /bf-swap || echo "swap: setup failed" >&2
fi
diag start
echo "== farm-test mode=$bf_mode"

if [ "$bf_mode" = js ]; then
  need_tools curl git
  ensure_bun
  case "${BF_CMD:-}" in
    *"--cwd ui"*)
      bun install --cwd ui --frozen-lockfile || bun install --cwd ui ;;
    *)
      bun install --frozen-lockfile || bun install ;;
  esac
elif [ "$bf_mode" = fmt ]; then
  need_tools curl git
  ensure_rustup
elif [ "$bf_mode" = pure-rust ]; then
  if [ "$(os)" = windows ]; then
    need_tools curl git
  else
    need_tools curl unzip git xz
  fi
  ensure_windows_toolchain_env
  ensure_rustup
  if fx_preflight_early_fmt "$BF_CMD"; then
    :
  else
    echo "== farm-test preflight_exit=10"
    diag end
    exit 10
  fi
  ensure_bun
  ensure_fast_linux_linker
  ensure_nextest
else
  if [ "$(os)" = windows ]; then
    need_tools curl git
  else
    need_tools curl unzip git xz
  fi
  ensure_windows_toolchain_env
  ensure_rustup
  if fx_preflight_early_fmt "$BF_CMD"; then
    :
  else
    echo "== farm-test preflight_exit=10"
    diag end
    exit 10
  fi
  ensure_bun
  ensure_zig 0.17.0
  ensure_all_linux_deps
  ensure_fast_linux_linker
  ensure_nextest
  # Only commands that build voice-processing (src-tauri's default features do) get the voice tools,
  # so every other farm run keeps its environment as it was.
  case "$BF_CMD" in *voice-processing* | *ferryx-rd-viewer* | *src-tauri* | *test-fleet/shard.mjs*) ensure_voice_build_tools ;; esac
  # The vendored OpenSSL build runs perl ./Configure, and Git Bash's perl lacks Locale::Maketext::Simple;
  # the runner's Strawberry Perl has it (build-test.yml keeps its cargo steps on pwsh for the same reason).
  if [ "$(os)" = windows ] && [ -x /c/Strawberry/perl/bin/perl.exe ]; then
    export OPENSSL_SRC_PERL='C:\Strawberry\perl\bin\perl.exe'
  fi
  [ -f src-tauri/vendor/ghostty/build.zig ] || git submodule update --init --recursive --depth 1
  # zig's own package fetch fails some of the time on hosted runners; curl with retries does not.
  bash scripts/zig-prefetch.sh src-tauri/vendor/ghostty || echo 'warning: zig package prefetch failed; the ghostty build fetches them itself'
  if [ "$(os)" = linux ] || [ "$(os)" = windows ]; then
    # Multi-GB staticlib/cdylib outputs overflow the runner disk; tests need only the rlib.
    [ -f src-tauri/Cargo.toml ] && sed -i 's/^crate-type = .*/crate-type = ["rlib"]/' src-tauri/Cargo.toml
  fi
  # tauri::generate_context! needs ui/dist (frontendDist) to exist at compile time.
  # Pure crate jobs under crates/, rustfmt, and policy scripts do not embed ui/dist.
  needs_ui=1
  case "$BF_CMD" in
    *test-fleet/shard.mjs*|*"--cwd ui"*|*gridFrameSeam*|*"src-tauri/Cargo.toml"*)
      case "$BF_CMD" in
        *"cargo fmt"*)
          case "$BF_CMD" in
            *"cargo check"*|*"cargo test"*|*"cargo clippy"*|*"cargo build"*|*"cargo nextest"*|*cargo-test-run.sh*) needs_ui=1 ;;
            *) needs_ui=0 ;;
          esac ;;
      esac ;;
    *"--manifest-path crates/"*|*crate-policy.mjs*|*release-workflow-policy.mjs*)
      needs_ui=0 ;;
  esac
  if [ "$needs_ui" = 1 ]; then
    bun install --frozen-lockfile || bun install
    bun install --cwd ui --frozen-lockfile || bun install --cwd ui
    bun run --cwd ui build
  else
    case "$BF_CMD" in
      *policy*|*ast-grep*) bun install --frozen-lockfile || bun install ;;
    esac
  fi
  if [ "$(os)" != linux ]; then
    bun scripts/fetch-ffmpeg.mjs
    ensure_windows_toolchain_env
  fi
fi

echo "== farm-test ref=$(git rev-parse HEAD) jobs=$(build_jobs) rustc=$(rustc --version 2>/dev/null || echo missing)"
echo "== farm-test cmd: $BF_CMD"
"${RUSTC_WRAPPER:-true}" --zero-stats >/dev/null 2>&1 || true
fx_preflight_install_shim
start=$(date +%s); set +e
bash -c "$BF_CMD"; rc=$?
set -e
fx_preflight_cleanup_shim
if [ "$rc" -eq 10 ] || [ "$rc" -eq 11 ]; then
  echo "== farm-test preflight_exit=$rc"
fi
echo "== farm-test cmd_seconds=$(( $(date +%s) - start )) exit=$rc"
diag end
if [ -n "${RUSTC_WRAPPER:-}" ]; then "$RUSTC_WRAPPER" --show-stats || true; else echo "sccache: not enabled"; fi
exit "$rc"
