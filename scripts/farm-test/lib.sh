#!/usr/bin/env bash
set -euo pipefail
BUILD_PROFILE="${BUILD_PROFILE:-dev}"
export CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=never CARGO_PROFILE_DEV_DEBUG=0 CARGO_NET_RETRY=10 CMAKE_POLICY_VERSION_MINIMUM=3.5
sh "$(dirname "${BASH_SOURCE[0]}")/../sccache/ci-profile.sh"

for _d in /usr/local/cargo/bin "$HOME/.cargo/bin"; do
  case ":$PATH:" in *":$_d:"*) ;; *) [ -d "$_d" ] && PATH="$_d:$PATH" ;; esac
done
export PATH
[ -d /usr/local/rustup ] && export RUSTUP_HOME="${RUSTUP_HOME:-/usr/local/rustup}"
[ "${FERRYX_CI_IMAGE:-0}" != "1" ] && [ -d /usr/local/cargo ] && export CARGO_HOME="${CARGO_HOME:-/usr/local/cargo}"
unset _d

os() {
  case "$(uname -s)" in
    Linux) echo linux;;
    Darwin) echo macos;;
    MINGW*|MSYS*|CYGWIN*) echo windows;;
    *) uname -s;;
  esac
}

as_root() {
  if [ "$(id -u 2>/dev/null || echo 1)" = 0 ]; then "$@"; elif command -v sudo >/dev/null; then sudo "$@"; else "$@"; fi
}

_BF_APT_UPDATED=0
apt_install() {
  command -v apt-get >/dev/null || return 0
  local missing=() pkg status
  for pkg in "$@"; do
    status=$(dpkg-query -W -f='${Status}\n' "$pkg" 2>/dev/null || true)
    [ "$status" = "install ok installed" ] || missing+=("$pkg")
  done
  [ "${#missing[@]}" -gt 0 ] || return 0
  local apt_net=(-o Acquire::Retries=3 -o Acquire::http::Timeout=15 -o Acquire::https::Timeout=15)
  if [ "$_BF_APT_UPDATED" = 0 ]; then
    as_root env DEBIAN_FRONTEND=noninteractive apt-get "${apt_net[@]}" update -qq
    _BF_APT_UPDATED=1
  fi
  as_root env DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 NEEDRESTART_MODE=l \
    apt-get "${apt_net[@]}" install -y -qq --no-install-recommends \
    -o Dpkg::Use-Pty=0 -o DPkg::Options::=--force-unsafe-io \
    "${missing[@]}" >/dev/null
}

need_tools() {
  if ! command -v curl >/dev/null && [ "$(os)" = linux ]; then apt_install curl ca-certificates; fi
  local missing=()
  for t in "$@"; do command -v "$t" >/dev/null || missing+=("$t"); done
  [ ${#missing[@]} -eq 0 ] && return 0
  if [ "$(os)" = linux ]; then
    local pkgs=(ca-certificates build-essential pkg-config)
    for t in "${missing[@]}"; do
      case "$t" in xz) pkgs+=(xz-utils);; *) pkgs+=("$t");; esac
    done
    apt_install "${pkgs[@]}"
    local still=()
    for t in "$@"; do command -v "$t" >/dev/null || still+=("$t"); done
    [ ${#still[@]} -eq 0 ] && return 0
    echo "need_tools: missing required tools on linux after install: ${still[*]}" >&2
    return 1
  else
    echo "need_tools: missing required tools on $(os): ${missing[*]}" >&2
    return 1
  fi
}

extract_zip() {
  local archive="$1" dest="$2"
  mkdir -p "$dest"
  if [ "$(os)" = windows ]; then
    local w_archive w_dest
    if command -v cygpath >/dev/null 2>&1; then
      w_archive=$(cygpath -w "$archive")
      w_dest=$(cygpath -w "$dest")
    else
      w_archive="$archive"
      w_dest="$dest"
    fi
    local win_tar="/c/Windows/System32/tar.exe"
    if [ -x "$win_tar" ]; then
      "$win_tar" -xf "$w_archive" -C "$w_dest" || {
        echo "extract_zip: $win_tar failed extracting $archive" >&2
        return 1
      }
    else
      powershell -NoProfile -Command "Expand-Archive -LiteralPath '$w_archive' -DestinationPath '$w_dest' -Force" || {
        echo "extract_zip: Expand-Archive failed extracting $archive" >&2
        return 1
      }
    fi
  else
    unzip -q -o "$archive" -d "$dest" || {
      echo "extract_zip: unzip failed extracting $archive" >&2
      return 1
    }
  fi
}

ensure_windows_toolchain_env() {
  [ "$(os)" = windows ] || return 0
  # OpenSSL vendored builds fail under Git Bash's MSYS perl; prepend Strawberry Perl like build-test.yml.
  if [ -d /c/Strawberry/perl/bin ]; then
    case ":$PATH:" in
      /c/Strawberry/perl/bin:*) ;;
      *) PATH="/c/Strawberry/perl/bin:$PATH" ;;
    esac
  fi
  if [ -d "$PWD/src-tauri/resources/ffmpeg/sdk/bin" ]; then
    case ":$PATH:" in
      *"$PWD/src-tauri/resources/ffmpeg/sdk/bin"*) ;;
      *) PATH="$PWD/src-tauri/resources/ffmpeg/sdk/bin:$PATH" ;;
    esac
  fi
  export PATH
}

ensure_rustup() {
  if ! command -v rustup >/dev/null; then
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  if ! command -v rustup >/dev/null; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.1 >/dev/null
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  command -v cc >/dev/null || [ "$(os)" != linux ] || apt_install build-essential pkg-config
}

ensure_protoc() {
  local v="$1" asset dir="$HOME/.build-farm/protoc-$1"
  case "$(os)" in
    linux) asset=linux-x86_64;;
    macos) asset=osx-aarch_64;;
    windows) asset=win64;;
  esac
  if [ ! -d "$dir" ]; then
    curl -fsSLo /tmp/protoc.zip "https://github.com/protocolbuffers/protobuf/releases/download/v$v/protoc-$v-$asset.zip" || {
      echo "ensure_protoc: download failed for protoc $v ($asset)" >&2
      return 1
    }
    extract_zip /tmp/protoc.zip "$dir" || {
      echo "ensure_protoc: extraction failed for protoc $v" >&2
      return 1
    }
    rm -f /tmp/protoc.zip
  fi
  export PROTOC="$dir/bin/protoc"
  [ "$(os)" = windows ] && PROTOC="$PROTOC.exe"
  [ -x "$PROTOC" ] || { echo "ensure_protoc: missing executable $PROTOC" >&2; return 1; }
  "$PROTOC" --version
}

ensure_bun() {
  if ! command -v bun >/dev/null; then
    export PATH="$HOME/.bun/bin:$PATH"
  fi
  if ! command -v bun >/dev/null; then
    if [ "$(os)" = windows ]; then
      powershell -NoProfile -Command "irm bun.sh/install.ps1 | iex" >/dev/null || {
        echo "ensure_bun: Windows bun install failed" >&2
        return 1
      }
    else
      curl -fsSL https://bun.sh/install | bash >/dev/null || {
        echo "ensure_bun: bun install failed" >&2
        return 1
      }
    fi
  fi
  command -v bun >/dev/null || {
    echo "ensure_bun: bun not found on PATH after install" >&2
    return 1
  }
  bun --version
}

# Normalize /etc/resolv.conf so Zig's resolver does not fail when a container omits the trailing newline.
ensure_resolv_conf() {
  local f=/etc/resolv.conf new=/tmp/.bf-resolv.new
  [ -r "$f" ] || return 0
  grep -E '^[[:space:]]*nameserver[[:space:]]+[0-9A-Fa-f:.]+' "$f" \
    | sed 's/[[:space:]]\+/ /g; s/^ //; s/ $//' > "$new" 2>/dev/null || true
  [ -s "$new" ] || { rm -f "$new"; return 0; }
  printf '\n' >> "$new"
  cmp -s "$new" "$f" && { rm -f "$new"; return 0; }
  if cat "$new" > "$f" 2>/dev/null; then
    echo "resolv.conf: normalized for zig resolver" >&2
  else
    echo "resolv.conf: write skipped, continuing" >&2
  fi
  rm -f "$new"
}

ensure_zig() {
  local v="$1" key dir="$HOME/.build-farm/zig-$1"
  ensure_resolv_conf
  if command -v zig >/dev/null 2>&1 && [ "$(zig version 2>/dev/null || true)" = "$v" ]; then
    zig version
    return 0
  fi
  case "$(os)-$(uname -m)" in
    linux-aarch64) key=aarch64-linux;;
    linux-*) key=x86_64-linux;;
    macos-*) key=aarch64-macos;;
    windows-*) key=x86_64-windows;;
  esac
  if [ ! -x "$dir/zig" ] && [ ! -x "$dir/zig.exe" ]; then
    rm -rf "$dir" /tmp/zig-x /tmp/zig.zip
    mkdir -p "$dir"
    if [ "$(os)" = windows ]; then
      curl -fsSLo /tmp/zig.zip "https://ziglang.org/download/$v/zig-$key-$v.zip" || {
        echo "ensure_zig: download failed for zig $v ($key)" >&2
        return 1
      }
      extract_zip /tmp/zig.zip /tmp/zig-x || {
        echo "ensure_zig: extraction failed for zig $v ($key)" >&2
        return 1
      }
      mv /tmp/zig-x/*/* "$dir/" || {
        echo "ensure_zig: layout unexpected extracting zig $v into $dir" >&2
        return 1
      }
      rm -rf /tmp/zig-x /tmp/zig.zip
    else
      curl -fsSL "https://ziglang.org/download/$v/zig-$key-$v.tar.xz" | tar -xJ -C "$dir" --strip-components=1 || {
        echo "ensure_zig: download/extract failed for zig $v ($key)" >&2
        return 1
      }
    fi
  fi
  [ -x "$dir/zig" ] || [ -x "$dir/zig.exe" ] || {
    echo "ensure_zig: zig $v executable missing in $dir after install" >&2
    return 1
  }
  export PATH="$dir:$PATH"
  zig version
}

ensure_nextest() {
  local v="${NEXTEST_VERSION:-0.9.154}" triple ext=tar.gz bin=cargo-nextest
  if command -v cargo-nextest >/dev/null 2>&1; then
    cargo-nextest --version 2>/dev/null | head -n 1 || true
    return 0
  fi
  case "$(os)-$(uname -m)" in
    linux-x86_64) triple=x86_64-unknown-linux-gnu ;;
    linux-aarch64) triple=aarch64-unknown-linux-gnu ;;
    macos-*) triple=universal-apple-darwin ;;
    windows-x86_64) triple=x86_64-pc-windows-msvc; ext=zip; bin=cargo-nextest.exe ;;
    *) return 0 ;;
  esac
  local dir="$HOME/.build-farm/nextest-$v"
  if [ ! -x "$dir/$bin" ]; then
    mkdir -p "$dir"
    local url="https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$v/cargo-nextest-$v-$triple.$ext"
    if [ "$ext" = zip ]; then
      if curl -fsSLo /tmp/nextest.zip "$url"; then
        extract_zip /tmp/nextest.zip "$dir" || true
        rm -f /tmp/nextest.zip
      fi
    else
      curl -fsSL "$url" | tar -xz -C "$dir" || true
    fi
    chmod +x "$dir/$bin" 2>/dev/null || true
  fi
  if [ -x "$dir/$bin" ]; then
    export PATH="$dir:$PATH"
    "$dir/$bin" --version 2>/dev/null | head -n 1 || true
  else
    echo "ensure_nextest: unavailable, tests will fall back to cargo test" >&2
  fi
}

# Checks out the submodules when ghostty is missing. A checkout that skips submodules still gets
# vendor/ghostty/zig-pkg back from actions/cache, and git refuses to clone into a non-empty folder.
ensure_ghostty_submodule() {
  local ghostty=src-tauri/vendor/ghostty aside='' status=0
  [ -f "$ghostty/build.zig" ] && return 0
  if [ -d "$ghostty/zig-pkg" ]; then
    # Beside the submodule, so both moves are renames on one filesystem.
    aside=$(mktemp -d "$ghostty-zig-pkg.XXXXXX") || return
    mv "$ghostty/zig-pkg" "$aside/zig-pkg" || return
  fi
  git submodule update --init --depth 1 -- "$ghostty" || status=$?
  if [ -n "$aside" ]; then
    mkdir -p "$ghostty" && mv "$aside/zig-pkg" "$ghostty/zig-pkg" && rmdir "$aside" || return
  fi
  return "$status"
}

# Fast Linux linking (clang + mold), matching scripts/provision-linux-build-host.sh so GHA
# runners and Linux build hosts both link 5-10x faster and share identical R2 sccache keys.
ensure_fast_linux_linker() {
  [ "$(os)" = linux ] || return 0
  [ "${HEADLESS:-0}" != 1 ] || return 0
  if ! command -v clang >/dev/null 2>&1 || ! command -v mold >/dev/null 2>&1; then
    apt_install clang mold || true
  fi
  command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1 || return 0
  case "$(uname -m)" in
    x86_64)
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:--C link-arg=-fuse-ld=mold}"
      echo "fast-linker: clang + mold (x86_64-unknown-linux-gnu)"
      ;;
    aarch64)
      export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-clang}"
      export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS:--C link-arg=-fuse-ld=mold}"
      echo "fast-linker: clang + mold (aarch64-unknown-linux-gnu)"
      ;;
  esac
}

ensure_all_linux_deps() {
  [ "$(os)" = linux ] || return 0
  if [ "${FERRYX_CI_IMAGE:-0}" = "1" ]; then
    as_root mkdir -p /run/sshd 2>/dev/null || mkdir -p /run/sshd 2>/dev/null || true
    echo "linux-deps: pre-baked CI container image (0s apt)"
    return 0
  fi
  apt_install libwebkit2gtk-4.1-dev build-essential file libxdo-dev libssl-dev \
    libayatana-appindicator3-dev librsvg2-dev patchelf libasound2-dev pkg-config cmake \
    libpipewire-0.3-dev libspa-0.2-dev libclang-dev clang mold meson ninja-build openssh-server \
    pipewire pipewire-bin wireplumber pipewire-pulse \
    libavutil-dev libavcodec-dev libavformat-dev libavfilter-dev \
    libswscale-dev libswresample-dev libavdevice-dev
  as_root mkdir -p /run/sshd
  local d b
  for d in /usr/include/*-linux-gnu*/libav* /usr/include/*-linux-gnu*/libsw*; do
    [ -e "$d" ] || continue
    b=$(basename "$d")
    [ -e "/usr/include/$b" ] || as_root ln -s "$d" "/usr/include/$b"
  done
}

ensure_tauri_linux_deps() {
  [ "$(os)" = linux ] || return 0
  apt_install libwebkit2gtk-4.1-dev build-essential file libxdo-dev libssl-dev \
    libayatana-appindicator3-dev librsvg2-dev patchelf libasound2-dev pkg-config cmake
}

# Extra native deps ferryx needs beyond the Tauri baseline: libspa-sys (pipewire), a
# PipeWire session for the virtual-mic test (tests/support/with-pipewire.sh),
# bindgen (libclang), ffmpeg-sys-next, and a Hangul face for the native renderer contract
# (the hosted image has none). Symlink multiarch headers into /usr/include.
ensure_ferryx_linux_deps() {
  [ "$(os)" = linux ] || return 0
  apt_install libpipewire-0.3-dev libspa-0.2-dev libclang-dev clang openssh-server \
    pipewire pipewire-bin wireplumber pipewire-pulse \
    libavutil-dev libavcodec-dev libavformat-dev libavfilter-dev \
    libswscale-dev libswresample-dev libavdevice-dev
  # The password tunnel test runs sshd as root, which needs its privilege separation directory;
  # Ubuntu creates it only when the ssh service starts.
  as_root mkdir -p /run/sshd
  local d b
  for d in /usr/include/*-linux-gnu*/libav* /usr/include/*-linux-gnu*/libsw*; do
    [ -e "$d" ] || continue
    b=$(basename "$d")
    [ -e "/usr/include/$b" ] || as_root ln -s "$d" "/usr/include/$b"
  done
}

# meson + ninja build the bundled libwebrtc-audio-processing (ferryx-rd-render feature
# `voice-processing`, meson >= 0.63; the src-tauri desktop feature turns it on); off MSVC its
# symbols are prefixed with rust-objcopy from the llvm-tools rustup component. On Windows meson
# needs the MSVC environment, and cl.exe needs a short cargo target directory: the bundled abseil
# sources sit 220 characters below it (ferryx-rd-render/build.rs refuses a longer one).
ensure_voice_build_tools() {
  local sysroot
  sysroot=$(rustc --print sysroot 2>/dev/null || true)
  if [ -z "$sysroot" ] || ! compgen -G "$sysroot/lib/rustlib/*/bin/llvm-objcopy*" >/dev/null; then
    rustup component add llvm-tools >/dev/null
  fi
  if [ "$(os)" = windows ]; then
    ensure_msvc_env
    # Hosted runners keep the workspace on D:, which has room for a debug target; C: does not.
    local drive=C
    [ -d /d ] && drive=D
    export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$drive:/t}"
  fi
  if ! command -v meson >/dev/null || ! command -v ninja >/dev/null; then
    case "$(os)" in
      linux) apt_install meson ninja-build;;
      macos) brew install meson ninja >/dev/null;;
      windows) python -m pip install --quiet meson ninja;;
    esac
  fi
  meson --version && ninja --version
}

# MSVC targets: meson has to find cl.exe, or it compiles the bundled C++ with whatever MinGW gcc
# is on PATH and the MSVC link cannot use the result. Imports the vcvars64 environment into this
# shell, which runs the farm command.
ensure_msvc_env() {
  command -v cl.exe >/dev/null && return 0
  local vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe" vs bat name value
  vs=$("$vswhere" -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 \
    -property installationPath | tr -d '\r')
  [ -n "$vs" ] || { echo "ensure_msvc_env: no Visual Studio C++ build tools found" >&2; return 1; }
  bat="$(mktemp -d)/msvc-env.bat"
  printf '@call "%s\\VC\\Auxiliary\\Build\\vcvars64.bat" >nul || exit /b 1\r\n@set\r\n' "$vs" >"$bat"
  while IFS='=' read -r name value; do
    case "$name" in
      Path|PATH) name=PATH; export PATH="$(cygpath -u -p "$value")";;
      INCLUDE|LIB|LIBPATH|VCINSTALLDIR|VCToolsInstallDir|VSINSTALLDIR|WindowsSdkDir|WindowsSDKVersion|UniversalCRTSdkDir|UCRTVersion)
        export "$name=$value";;
      *) continue;;
    esac
  done < <(cmd //c "$(cygpath -w "$bat")" | tr -d '\r')
  command -v cl.exe >/dev/null || { echo "ensure_msvc_env: cl.exe is still not on PATH" >&2; return 1; }
  echo "MSVC environment: $vs"
}

# Shared S3 compilation cache. Activates only when SCCACHE_ENDPOINT and AWS credentials are set.
# Pins sccache 0.21.0 for basedirs (cross-checkout/cross-host keys) and incremental caching,
# and sets SCCACHE_IDLE_TIMEOUT=0 so long single-crate compiles do not expire the server.
ensure_sccache() {
  [ -n "${SCCACHE_ENDPOINT:-}" ] && [ -n "${AWS_ACCESS_KEY_ID:-}" ] && [ -n "${AWS_SECRET_ACCESS_KEY:-}" ] || return 0
  local v="${SCCACHE_VERSION:-0.21.0}" triple bin
  case "$(os)-$(uname -m)" in
    linux-x86_64) triple=x86_64-unknown-linux-musl;;
    linux-aarch64) triple=aarch64-unknown-linux-musl;;
    macos-arm64) triple=aarch64-apple-darwin;;
    macos-x86_64) triple=x86_64-apple-darwin;;
    *) triple=;;
  esac
  local dir="$HOME/.build-farm/sccache-$v"
  if [ -n "$triple" ] && [ ! -x "$dir/sccache" ]; then
    mkdir -p "$dir"
    curl -sSL "https://github.com/mozilla/sccache/releases/download/v$v/sccache-v$v-$triple.tar.gz" \
      | tar -xz -C "$dir" --strip-components=1 "sccache-v$v-$triple/sccache" \
      || echo "sccache: download of $v failed" >&2
    chmod +x "$dir/sccache" 2>/dev/null || true
  fi
  if [ -x "$dir/sccache" ]; then bin="$dir/sccache"; else bin=$(command -v sccache || true); fi
  [ -n "$bin" ] || { echo "sccache: unavailable, continuing uncached" >&2; return 0; }
  export RUSTC_WRAPPER="$bin"
  unset SCCACHE_REDIS SCCACHE_REDIS_ENDPOINT SCCACHE_DIR SCCACHE_GHA_ENABLED AWS_PROFILE
  export SCCACHE_IDLE_TIMEOUT="${SCCACHE_IDLE_TIMEOUT:-0}"
  # The shared Cloudflare R2 bucket, with the key prefix the build hosts' sccache-wrap uses.
  export SCCACHE_BUCKET="${SCCACHE_BUCKET:-ferryx-sccache}"
  export SCCACHE_REGION="${SCCACHE_REGION:-auto}"
  export SCCACHE_S3_KEY_PREFIX="${SCCACHE_S3_KEY_PREFIX:-ferryx-v2}"
  export SCCACHE_S3_USE_SSL="${SCCACHE_S3_USE_SSL:-true}"
  export SCCACHE_ALLOW_INCREMENTAL="${SCCACHE_ALLOW_INCREMENTAL:-cache}"
  export SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS="${SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS:-CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH}"
  local root; root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
  export SCCACHE_BASEDIRS="${SCCACHE_BASEDIRS:-$root:${CARGO_HOME:-$HOME/.cargo}:$HOME}"
  "$bin" --stop-server >/dev/null 2>&1 || true
  "$bin" --start-server >/dev/null 2>&1 || true
  "$bin" --show-stats 2>/dev/null | grep -iE 'cache location|base directories|version' || true
}

cpu_quota() {
  local q p
  if [ -r /sys/fs/cgroup/cpu.max ]; then
    read -r q p < /sys/fs/cgroup/cpu.max
    if [ "$q" != "max" ] && [ -n "$p" ] && [ "$p" -gt 0 ] 2>/dev/null && [ "$q" -gt 0 ] 2>/dev/null; then
      echo $(( (q + p - 1) / p ))
      return
    fi
  fi
  if [ -r /sys/fs/cgroup/cpu/cpu.cfs_quota_us ] && [ -r /sys/fs/cgroup/cpu/cpu.cfs_period_us ]; then
    q=$(cat /sys/fs/cgroup/cpu/cpu.cfs_quota_us)
    p=$(cat /sys/fs/cgroup/cpu/cpu.cfs_period_us)
    if [ "$q" -gt 0 ] 2>/dev/null && [ "$p" -gt 0 ] 2>/dev/null; then
      echo $(( (q + p - 1) / p ))
      return
    fi
  fi
  getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 2
}

build_jobs() {
  local cpus mem_gb
  if [ -n "${BUILD_JOBS:-}" ]; then echo "$BUILD_JOBS"; return; fi
  cpus=$(cpu_quota)
  if [ -r /proc/meminfo ]; then
    mem_gb=$(( $(awk '/MemTotal/{print $2}' /proc/meminfo) / 1048576 ))
    [ "$mem_gb" -lt 1 ] && mem_gb=1
    local by_mem=$(( (mem_gb + 2) / 3 ))
    [ "$by_mem" -lt "$cpus" ] && cpus=$by_mem
  fi
  [ "$cpus" -lt 1 ] && cpus=1
  echo "$cpus"
}

echo "== farm-test recipe on $(os) $(uname -m), cpus=$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc), jobs=$(build_jobs)"
