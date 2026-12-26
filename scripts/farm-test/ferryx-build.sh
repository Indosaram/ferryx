#!/usr/bin/env bash
# Full Ferryx Linux/macOS compile recipe (plus optional HEADLESS=1 glibc-2.31 ferryx-cli check).
set -euo pipefail
# shellcheck source=lib.sh
source "$(cd "$(dirname "$0")" && pwd)/lib.sh"

if [ "$(os)" = windows ]; then
  need_tools curl git
else
  need_tools curl unzip git xz
fi
ensure_windows_toolchain_env
ensure_rustup
ensure_bun
ensure_zig 0.17.0
ensure_tauri_linux_deps
ensure_ferryx_linux_deps
ensure_voice_build_tools
ensure_sccache
[ -f src-tauri/vendor/ghostty/build.zig ] || git submodule update --init --recursive --depth 1
if [ "$(os)" = linux ]; then
  # The staticlib/cdylib outputs are multi-GB and overflow a 32 GB runner.
  [ -f src-tauri/Cargo.toml ] && sed -i 's/^crate-type = .*/crate-type = ["rlib"]/' src-tauri/Cargo.toml
fi
bun install --frozen-lockfile || bun install
bun install --cwd ui --frozen-lockfile || bun install --cwd ui
bun run --cwd ui build
if [ "$(os)" != linux ]; then
  bun scripts/fetch-ffmpeg.mjs
  ensure_windows_toolchain_env
fi
if [ "$BUILD_PROFILE" = release ]; then
  cargo build --manifest-path src-tauri/Cargo.toml --release -j "$(build_jobs)"; out="${CARGO_TARGET_DIR:-target}/release"
else
  cargo build --manifest-path src-tauri/Cargo.toml -j "$(build_jobs)"; out="${CARGO_TARGET_DIR:-target}/debug"
fi
ls -la "$out" | grep -E ' ferryx[-a-z]*(\.exe)?$'

# Headless `ferryx-cli` for provider images. Opt-in: HEADLESS=1.
build_headless() {
  [ "${HEADLESS:-0}" = 1 ] || return 0
  command -v objdump >/dev/null || apt_install binutils
  ensure_zig 0.17.0
  command -v cargo-zigbuild >/dev/null \
    || cargo install cargo-zigbuild --version 0.24.1 --locked
  if command -v rustup >/dev/null; then
    rustup target list --installed | grep -qx x86_64-unknown-linux-gnu \
      || rustup target add x86_64-unknown-linux-gnu
  fi
  cargo zigbuild --manifest-path src-tauri/Cargo.toml --release --locked \
    --target x86_64-unknown-linux-gnu.2.31 --no-default-features \
    --bin ferryx-cli -j "$(build_jobs)"
  local out="${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-gnu/release/ferryx-cli"
  test -s "$out"
  local extra
  extra=$(objdump -p "$out" | awk '$1 == "NEEDED" { print $2 }' \
    | grep -Ev '^(libc|libm|libgcc_s|libpthread|libdl|librt|libutil|ld-linux-x86-64)\.so(\.[0-9]+)*$' || true)
  if [ -n "$extra" ]; then
    echo "ferryx-cli links non-C-runtime libraries: $extra" >&2
    return 1
  fi
  local glibc
  glibc=$(objdump -T "$out" | grep -o 'GLIBC_[0-9.]*' | sort -V | tail -1)
  if [ "$(printf '%s\n' GLIBC_2.31 "$glibc" | sort -V | tail -1)" != GLIBC_2.31 ]; then
    echo "ferryx-cli glibc floor $glibc exceeds GLIBC_2.31" >&2
    return 1
  fi
  echo "headless ferryx-cli: $out glibc_floor=$glibc"
  sha256sum "$out" 2>/dev/null || shasum -a 256 "$out"
}
build_headless
