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

# Classify BF_CMD so lightweight jobs (js, fmt, pure-rust crates, vt-rust crates) skip heavy
# Linux GUI/media apt installs, WebKit/PipeWire/FFmpeg, and 18 GB swap provisioning.
classify_crate_mode() {
  case "$1" in
    browser-engine-protocol|ferryx-account|ferryx-agent-control-proto|ferryx-agent-detect|\
    ferryx-attach-core|ferryx-browser|ferryx-browser-import|ferryx-calendar|ferryx-core|\
    ferryx-daemon-protocol|ferryx-foundation|ferryx-hub|ferryx-hub-agent|ferryx-hub-checkpoint|\
    ferryx-hub-chat|ferryx-hub-lanes|ferryx-hub-ops|ferryx-hub-policy|ferryx-hub-supervisor|\
    ferryx-hub-core|ferryx-hub-engine|ferryx-hub-http|ferryx-hub-proto|ferryx-hub-sync|\
    ferryx-hub-voice|ferryx-mail|ferryx-mail-core|ferryx-mail-proto|\
    ferryx-mobile-ffi|ferryx-notify|ferryx-paired-host|ferryx-power|ferryx-ptykeeper|ferryx-relay|\
    ferryx-remote-chat|ferryx-remote-core|ferryx-remote-push|ferryx-terminal-types|\
    ferryx-theme|fxsh|keyferryx|keyferryx-core|session-core)
      echo pure-rust ;;
    ferryx-agent-accounts|ferryx-agent-control|ferryx-browser-host|ferryx-cloud-host|\
    ferryx-daemon-client|ferryx-dag|ferryx-file-preview|ferryx-mcp-server|ferryx-native-vt|\
    ferryx-paired-host-runtime|ferryx-reference-chat|ferryx-remote-direct|\
    ferryx-remote-relay-client|ferryx-remote-ssh-server|ferryx-scope|ferryx-session|\
    ferryx-terminal-runtime|ferryx-vault|ferryx-worktree)
      echo vt-rust ;;
    *)
      echo full ;;
  esac
}

bf_mode="${BF_MODE:-auto}"
if [ "$bf_mode" = auto ] || [ -z "$bf_mode" ]; then
  bf_mode=full
  case "${BF_CMD:-}" in
    *"cargo check"*|*"cargo test"*|*"cargo clippy"*|*"cargo build"*|*"cargo nextest"*|*cargo-test-run.sh*|*test-fleet/shard.mjs*|*gridFrameSeam*)
      case "${BF_CMD:-}" in
        *"src-tauri"*|*test-fleet/shard.mjs*|*gridFrameSeam*|*voice-processing*|*"--workspace"*)
          bf_mode=full ;;
        *"crates/"*"/Cargo.toml"*)
          manifests=$(printf '%s\n' "${BF_CMD:-}" | grep -oE 'crates/[A-Za-z0-9._-]+/Cargo\.toml' | sort -u || true)
          if [ -n "$manifests" ]; then
            bf_mode=pure-rust
            for _m in $manifests; do
              _c=${_m#crates/}; _c=${_c%/Cargo.toml}
              _cm=$(classify_crate_mode "$_c")
              if [ "$_cm" = full ]; then
                bf_mode=full
                break
              elif [ "$_cm" = vt-rust ]; then
                bf_mode=vt-rust
              fi
            done
          fi ;;
      esac ;;
    *"cargo fmt"*)
      bf_mode=fmt ;;
    *)
      bf_mode=js ;;
  esac
fi

# Only commands that compile the heavy src-tauri app binary/lib need extra disk & 18 GB swap
# on hosted Linux VMs (saves ~90s on ferryx-daemon, ferryx-cli, ferryx-rd, and other full crates).
needs_heavy_swap=0
case "${BF_CMD:-}" in
  *"src-tauri"*|*test-fleet/shard.mjs*|*gridFrameSeam*|*"--workspace"*) needs_heavy_swap=1 ;;
esac
if [ "$bf_mode" = full ] && [ "$needs_heavy_swap" = 1 ] && [ ! -f /.dockerenv ] && [ -n "${GITHUB_ACTIONS:-}" ] && [ "$(os)" = linux ] && ! swapon --show 2>/dev/null | grep -q /bf-swap; then
  # Older hosted runners left ~14 GB free on / and 7 GB RAM; current ubuntu-24.04 runners have
  # ~65+ GB free and 16 GB RAM. Only delete preinstalled SDKs (~100s) when / is below 45 GB
  # (enough for the 18 GB swapfile + ~14 GB target + headroom), and always add swap (<1s).
  _avail_gb=$(df -BG --output=avail / 2>/dev/null | awk 'NR==2 { gsub(/[^0-9]/, "", $1); print $1 + 0 }')
  if [ "${_avail_gb:-0}" -lt 45 ]; then
    as_root rm -rf /usr/local/lib/android /usr/share/dotnet /opt/ghc /usr/local/.ghcup \
      /opt/hostedtoolcache/CodeQL /usr/local/share/powershell /usr/local/share/swift /usr/local/julia* || true
  fi
  as_root fallocate -l 18G /bf-swap && as_root chmod 600 /bf-swap \
    && as_root mkswap /bf-swap >/dev/null && as_root swapon /bf-swap || echo "swap: setup failed" >&2
fi
# Share one cross-run prebuilt libghostty-vt cache directory across all OSes (cached by
# actions/cache in farm-test.yml) so `zig build -Demit-lib-vt -Doptimize=ReleaseFast` (~4.5-5m)
# runs only once per Ghostty SHA bump instead of on every vt-rust/full runner.
ghostty_cache_dir_native() {
  local dir="$HOME/.build-farm/ghostty-vt-cache"
  mkdir -p "$dir"
  if command -v cygpath >/dev/null 2>&1; then cygpath -w "$dir"; else printf '%s' "$dir"; fi
}

# Prints the Unix path of a verified prebuilt libghostty-vt cache entry (`.complete` present)
# matching `src-tauri/native_terminal/build_ghostty.rs`, or returns 1 on cache miss.
ghostty_vt_cached_entry() {
  local bg="src-tauri/native_terminal/build_ghostty.rs"
  [ -f "$bg" ] || return 1
  local sha zig_ver schema zig_target entry
  sha=$(sed -nE 's/^pub const EXPECTED_GHOSTTY_SHA: &str = "([^"]+)".*/\1/p' "$bg" | head -n 1)
  zig_ver=$(sed -nE 's/^pub const REQUIRED_ZIG_VERSION: &str = "([^"]+)".*/\1/p' "$bg" | head -n 1)
  schema=$(sed -nE 's/^const ARTIFACT_CACHE_SCHEMA: &str = "([^"]+)".*/\1/p' "$bg" | head -n 1)
  [ -n "$sha" ] && [ -n "$zig_ver" ] && [ -n "$schema" ] || return 1
  case "$(os)-$(uname -m)" in
    linux-x86_64) zig_target=x86_64-linux-gnu ;;
    linux-aarch64) zig_target=aarch64-linux-gnu ;;
    macos-*) zig_target=aarch64-macos ;;
    windows-*) zig_target=x86_64-windows-msvc ;;
    *) return 1 ;;
  esac
  entry="$HOME/.build-farm/ghostty-vt-cache/${sha}-zig${zig_ver}-${zig_target}-ReleaseFast-${schema}"
  [ -f "$entry/.complete" ] || return 1
  printf '%s' "$entry"
}

# On Linux dev/test runs, link system libssl-dev instead of compiling vendored OpenSSL 3.6.3
# from source (~3m44s uncached per runner). Release builds always keep vendored OpenSSL.
enable_linux_system_openssl_for_dev() {
  [ "$(os)" = linux ] || return 0
  [ "${BUILD_PROFILE:-dev}" != release ] || return 0
  [ -z "${OPENSSL_NO_VENDOR:-}" ] && [ -z "${OPENSSL_DIR:-}" ] || return 0
  [ -f /usr/include/openssl/ssl.h ] || return 0
  local libdir=""
  for cand in /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu /usr/lib; do
    if [ -f "$cand/libssl.so" ] || [ -f "$cand/libssl.a" ]; then
      libdir="$cand"
      break
    fi
  done
  [ -n "$libdir" ] || return 0
  export OPENSSL_NO_VENDOR=1
  export OPENSSL_INCLUDE_DIR=/usr/include
  export OPENSSL_LIB_DIR="$libdir"
  echo "== farm-test openssl=system ($libdir)"
}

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
elif [ "$bf_mode" = pure-rust ] || [ "$bf_mode" = vt-rust ]; then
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
  enable_linux_system_openssl_for_dev
  if [ "$(os)" = linux ]; then
    command -v cmake >/dev/null 2>&1 || apt_install cmake
  fi
  if [ "$(os)" = windows ] && [ -x /c/Strawberry/perl/bin/perl.exe ]; then
    export OPENSSL_SRC_PERL='C:\Strawberry\perl\bin\perl.exe'
  fi
  if [ "$bf_mode" = vt-rust ]; then
    export FERRYX_GHOSTTY_CACHE_DIR="$(ghostty_cache_dir_native)"
    _needs_ghostty_src=0
    case "${BF_CMD:-}" in *ferryx-vt*|*ghostty*) _needs_ghostty_src=1 ;; esac
    if [ "$_needs_ghostty_src" = 0 ] && _ghostty_entry=$(ghostty_vt_cached_entry); then
      if command -v cygpath >/dev/null 2>&1; then
        export FERRYX_GHOSTTY_VT_PREFIX="$(cygpath -w "$_ghostty_entry")"
      else
        export FERRYX_GHOSTTY_VT_PREFIX="$_ghostty_entry"
      fi
      echo "== farm-test ghostty-vt=cached ($FERRYX_GHOSTTY_VT_PREFIX)"
    else
      echo "== farm-test ghostty-vt=checkout (building/checking via Zig 0.17.0)"
      ensure_zig 0.17.0
      ensure_ghostty_submodule
      if ! ghostty_vt_cached_entry >/dev/null 2>&1; then
        bash scripts/zig-prefetch.sh src-tauri/vendor/ghostty || echo 'warning: zig package prefetch failed; the ghostty build fetches them itself'
      fi
    fi
  fi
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
  ensure_all_linux_deps
  # The engine's test binaries load libcef.so, which needs NSS and NSPR. Hosted runners have them
  # preinstalled; a CI image built before libnss3 joined its Dockerfile does not.
  case "$BF_CMD" in *crates/ferryx-browser-engine/*) apt_install libnss3 ;; esac
  ensure_fast_linux_linker
  ensure_nextest
  enable_linux_system_openssl_for_dev
  export FERRYX_GHOSTTY_CACHE_DIR="$(ghostty_cache_dir_native)"
  # Only commands that build voice-processing (src-tauri's default features do) get the voice tools,
  # so every other farm run keeps its environment as it was.
  case "$BF_CMD" in *voice-processing* | *ferryx-rd-viewer* | *src-tauri* | *test-fleet/shard.mjs*) ensure_voice_build_tools ;; esac
  # The vendored OpenSSL build runs perl ./Configure, and Git Bash's perl lacks Locale::Maketext::Simple;
  # the runner's Strawberry Perl has it (build-test.yml keeps its cargo steps on pwsh for the same reason).
  if [ "$(os)" = windows ] && [ -x /c/Strawberry/perl/bin/perl.exe ]; then
    export OPENSSL_SRC_PERL='C:\Strawberry\perl\bin\perl.exe'
  fi
  _needs_ghostty_src=0
  case "${BF_CMD:-}" in *"src-tauri"*|*test-fleet/shard.mjs*|*ferryx-vt*|*ghostty*) _needs_ghostty_src=1 ;; esac
  if [ "$_needs_ghostty_src" = 0 ] && _ghostty_entry=$(ghostty_vt_cached_entry); then
    if command -v cygpath >/dev/null 2>&1; then
      export FERRYX_GHOSTTY_VT_PREFIX="$(cygpath -w "$_ghostty_entry")"
    else
      export FERRYX_GHOSTTY_VT_PREFIX="$_ghostty_entry"
    fi
    echo "== farm-test ghostty-vt=cached ($FERRYX_GHOSTTY_VT_PREFIX)"
  else
    ensure_zig 0.17.0
    ensure_ghostty_submodule
    if _ghostty_entry=$(ghostty_vt_cached_entry); then
      echo "== farm-test ghostty-vt=cached-dir ($_ghostty_entry)"
    else
      echo "== farm-test ghostty-vt=miss (prefetching + building via Zig 0.17.0)"
      # zig's own package fetch fails some of the time on hosted runners; curl with retries does not.
      bash scripts/zig-prefetch.sh src-tauri/vendor/ghostty || echo 'warning: zig package prefetch failed; the ghostty build fetches them itself'
    fi
  fi
  if [ "$(os)" = linux ] || [ "$(os)" = windows ]; then
    # Multi-GB staticlib/cdylib outputs overflow the runner disk; tests need only the rlib.
    [ -f src-tauri/Cargo.toml ] && sed -i 's/^crate-type = .*/crate-type = ["rlib"]/' src-tauri/Cargo.toml
  fi
  # tauri::generate_context! needs ui/dist (frontendDist) to exist at compile time.
  # Pure crate jobs under crates/, rustfmt, and policy scripts do not embed ui/dist.
  # Dev/test Cargo jobs (shard.mjs, clippy, check, cargo test) only need an existing ui/dist
  # directory (plus ui/node_modules for relay_two_node's bun check script), not tsc + vite build (~68s).
  ui_mode=build
  if [ "$BUILD_PROFILE" != release ]; then
    case "$BF_CMD" in
      *"--cwd ui"*|*gridFrameSeam*|*"ui/dist"*|*"tauri build"*)
        ui_mode=build ;;
      *test-fleet/shard.mjs*integration*|*relay_two_node*)
        ui_mode=deps ;;
      *test-fleet/shard.mjs*)
        ui_mode=stub ;;
      *"src-tauri/Cargo.toml"*)
        case "$BF_CMD" in
          *"cargo fmt"*)
            case "$BF_CMD" in
              *"cargo check"*|*"cargo test"*|*"cargo clippy"*|*"cargo build"*|*"cargo nextest"*|*cargo-test-run.sh*) ui_mode=stub ;;
              *) ui_mode=none ;;
            esac ;;
          *"cargo test"*|*"cargo nextest"*|*cargo-test-run.sh*)
            case "$BF_CMD" in
              *"--bins"*|*"--lib"*) ui_mode=stub ;;
              *) ui_mode=deps ;;
            esac ;;
          *) ui_mode=stub ;;
        esac ;;
      *"--manifest-path crates/"*|*crate-policy.mjs*|*release-workflow-policy.mjs*)
        ui_mode=none ;;
    esac
  fi
  case "$ui_mode" in
    build)
      bun install --frozen-lockfile || bun install
      bun install --cwd ui --frozen-lockfile || bun install --cwd ui
      bun run --cwd ui build ;;
    deps)
      bun install --cwd ui --frozen-lockfile || bun install --cwd ui
      mkdir -p ui/dist
      [ -f ui/dist/index.html ] || printf '<!doctype html>\n' > ui/dist/index.html ;;
    stub)
      mkdir -p ui/dist
      [ -f ui/dist/index.html ] || printf '<!doctype html>\n' > ui/dist/index.html ;;
    none)
      case "$BF_CMD" in
        *policy*|*ast-grep*) bun install --frozen-lockfile || bun install ;;
      esac ;;
  esac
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
