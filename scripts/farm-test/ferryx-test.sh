#!/usr/bin/env bash
# Ferryx verification recipe: sets up toolchain/deps and shared sccache, then runs one
# cargo check/test command (BF_CMD). Invoked by .github/workflows/farm-test.yml.
set -euo pipefail
# shellcheck source=lib.sh
source "$(cd "$(dirname "$0")" && pwd)/lib.sh"

diag() {
  echo "== farm-test diag: $1"; free -m 2>/dev/null || true; df -h / /mnt 2>/dev/null || true
  { as_root dmesg 2>/dev/null || true; } | grep -iE 'oom|killed process' | tail -5 || true
}
trap 'diag TERM; exit 143' TERM
if [ -n "${GITHUB_ACTIONS:-}" ] && [ "$(os)" = linux ] && ! swapon --show 2>/dev/null | grep -q /bf-swap; then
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
need_tools curl unzip git xz
ensure_rustup
ensure_bun
ensure_zig 0.17.0
ensure_tauri_linux_deps
ensure_ferryx_linux_deps
# Only commands that build voice-processing (src-tauri's default features do) get the voice tools,
# so every other farm run keeps its environment as it was.
case "$BF_CMD" in *voice-processing* | *src-tauri*) ensure_voice_build_tools ;; esac
# The vendored OpenSSL build runs perl ./Configure, and Git Bash's perl lacks Locale::Maketext::Simple;
# the runner's Strawberry Perl has it (build-test.yml keeps its cargo steps on pwsh for the same reason).
if [ "$(os)" = windows ] && [ -x /c/Strawberry/perl/bin/perl.exe ]; then
  export OPENSSL_SRC_PERL='C:\Strawberry\perl\bin\perl.exe'
fi
ensure_sccache
[ -f src-tauri/vendor/ghostty/build.zig ] || git submodule update --init --recursive --depth 1
if [ "$(os)" = linux ] || [ "$(os)" = windows ]; then
  # Multi-GB staticlib/cdylib outputs overflow the runner disk; tests need only the rlib.
  [ -f src-tauri/Cargo.toml ] && sed -i 's/^crate-type = .*/crate-type = ["rlib"]/' src-tauri/Cargo.toml
fi
# tauri::generate_context! needs ui/dist (frontendDist) to exist at compile time.
bun install --cwd ui --frozen-lockfile || bun install --cwd ui
bun run --cwd ui build
echo "== farm-test ref=$(git rev-parse HEAD) jobs=$(build_jobs) rustc=$(rustc --version 2>/dev/null || echo missing)"
echo "== farm-test cmd: $BF_CMD"
"${RUSTC_WRAPPER:-true}" --zero-stats >/dev/null 2>&1 || true
start=$(date +%s); set +e
bash -c "$BF_CMD"; rc=$?
set -e
echo "== farm-test cmd_seconds=$(( $(date +%s) - start )) exit=$rc"
diag end
if [ -n "${RUSTC_WRAPPER:-}" ]; then "$RUSTC_WRAPPER" --show-stats || true; else echo "sccache: not enabled"; fi
exit "$rc"
