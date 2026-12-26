set -euo pipefail
# Provision a fresh Debian/Ubuntu sandbox for a Ferryx Linux build and check the repository
# out at one revision. The `cloud` transport of scripts/build-remote.sh (ferryx-cli cloud
# boxes) reads this file and runs it inside the sandbox, so it never runs on the host that
# reads it.
#   $1 = repo url, $2 = revision, $3 = checkout dir (default /work)
export DEBIAN_FRONTEND=noninteractive
SUDO=
[ "$(id -u)" = 0 ] || SUDO=sudo
# E2B writes /etc/resolv.conf without a final newline, which zig's resolver rejects
# (ResolvConfParseFailed) when ghostty's build fetches its packages.
if [ -s /etc/resolv.conf ] && [ -n "$(tail -c 1 /etc/resolv.conf)" ]; then
  echo | $SUDO tee -a /etc/resolv.conf >/dev/null
fi
$SUDO apt-get update -qq
$SUDO apt-get install -y -qq build-essential cmake pkg-config libssl-dev curl git unzip xz-utils zstd \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev \
  libxdo-dev libasound2-dev protobuf-compiler clang libclang-dev mold meson ninja-build \
  libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libva-dev libdrm-dev \
  pipewire pipewire-bin wireplumber pipewire-pulse \
  libgbm-dev libegl-dev libgl-dev libxcb1-dev libxcb-shm0-dev \
  libxcb-randr0-dev libxcb-xfixes0-dev libx11-dev libxext-dev \
  libxrandr-dev libxfixes-dev libxtst-dev libxi-dev \
  fonts-dejavu-core fonts-noto-color-emoji fonts-noto-cjk openssh-server
# The password tunnel test runs sshd as root, which needs its privilege separation directory.
$SUDO mkdir -p /run/sshd
# webrtc-audio-processing's meson.build needs meson >= 0.63 and Ubuntu 22.04 ships 0.61: take a
# newer one from PyPI into a venv (PEP 668 refuses system pip) and link it ahead of /usr/bin.
meson_version=$(meson --version 2>/dev/null || echo 0)
if [ "$(printf '%s\n' 0.63 "$meson_version" | sort -V | head -n1)" != 0.63 ]; then
  $SUDO apt-get install -y -qq --no-install-recommends python3-venv
  $SUDO python3 -m venv /opt/ferryx-meson
  $SUDO /opt/ferryx-meson/bin/pip install --quiet --upgrade 'meson>=0.63'
  $SUDO ln -sf /opt/ferryx-meson/bin/meson /usr/local/bin/meson
fi
# The rustc rust-toolchain.toml pins (CI and every host use it, so they share sccache
# entries); clippy/rustfmt are what the gate commands need, and --profile minimal excludes them.
if ! command -v cargo >/dev/null 2>&1; then
  curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.1 --component clippy --component rustfmt --component llvm-tools
fi
# Present only when rustup installed into $HOME; images with a system Rust (instabox: /opt/rust
# behind /usr/local/bin/cargo) have none and already put cargo on PATH.
[ ! -f "$HOME/.cargo/env" ] || . "$HOME/.cargo/env"
# Fast Linux linking (clang + mold) and 256 CGUs matching provision-linux-build-host.sh & farm-test.
rust_target=x86_64-unknown-linux-gnu
[ "$(uname -m)" != aarch64 ] || rust_target=aarch64-unknown-linux-gnu
cargo_cfg="${CARGO_HOME:-$HOME/.cargo}/config.toml"
mkdir -p "$(dirname "$cargo_cfg")"
if command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
  if [ ! -f "$cargo_cfg" ] || ! grep -q 'fuse-ld=mold' "$cargo_cfg"; then
    cat >> "$cargo_cfg" <<EOF

[target.$rust_target]
linker = "clang"
rustflags = ["-C", "link-arg=-fuse-ld=mold"]

[profile.dev]
debug = "line-tables-only"
codegen-units = 256

[profile.dev.package."*"]
debug = false
EOF
  fi
fi
if ! command -v cargo-nextest >/dev/null 2>&1; then
  mkdir -p "$HOME/.cargo/bin"
  curl -fsSL "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.154/cargo-nextest-0.9.154-${rust_target}.tar.gz" \
    | tar -xz -C "$HOME/.cargo/bin" || true
  chmod +x "$HOME/.cargo/bin/cargo-nextest" 2>/dev/null || true
fi
if ! command -v bun >/dev/null 2>&1; then
  curl -fsSL https://bun.sh/install | bash
fi
export PATH="$HOME/.bun/bin:$PATH"
# ZIG <arch> comes FIRST in the release filename (zig-aarch64-linux-0.17.0);
# zig-linux-<arch> is a 404. The pinned ghostty submodule refuses any other version.
if ! { command -v zig >/dev/null 2>&1 && [ "$(zig version)" = 0.17.0 ]; }; then
  zigarch=x86_64
  if [ "$(uname -m)" = aarch64 ]; then zigarch=aarch64; fi
  if curl -fsSL -o /tmp/zig.tar.xz "https://ziglang.org/download/0.17.0/zig-${zigarch}-linux-0.17.0.tar.xz"; then
    $SUDO tar xf /tmp/zig.tar.xz -C /opt
    $SUDO ln -sfn "/opt/zig-${zigarch}-linux-0.17.0/zig" /usr/local/bin/zig
  else
    # Sandboxes with an egress allowlist (Daytona's lower tiers reset ziglang.org) still
    # reach PyPI, whose `ziglang` wheel carries the same official 0.17.0 toolchain.
    wheel=$(curl -fsSL https://pypi.org/pypi/ziglang/0.17.0/json |
      grep -o "https://files.pythonhosted.org/[^\"]*manylinux[^\"]*_${zigarch}[^\"]*\.whl" | head -1)
    curl -fsSL -o /tmp/zig.whl "$wheel"
    $SUDO rm -rf /opt/zig-pypi-0.17.0 && $SUDO mkdir -p /opt/zig-pypi-0.17.0
    $SUDO unzip -q -o /tmp/zig.whl -d /opt/zig-pypi-0.17.0
    $SUDO chmod +x /opt/zig-pypi-0.17.0/ziglang/zig
    $SUDO ln -sfn /opt/zig-pypi-0.17.0/ziglang/zig /usr/local/bin/zig
  fi
  zig version
fi
work=${3:-/work}
# Only a path outside the user's reach (the default /work) needs sudo; creating a $HOME path with
# it would leave its parents (~/code) owned by root.
mkdir -p "$work" 2>/dev/null || $SUDO mkdir -p "$work"
[ -w "$work" ] || $SUDO chown "$(id -u):$(id -g)" "$work"
git clone --quiet "$1" "$work" && cd "$work"
# A clone has every remote branch, so the plain rev is enough; fetch only as a fallback.
# (Do not rely on a branch name: the revision may be a raw SHA with no branch.)
git checkout --quiet "$2" 2>/dev/null || { git fetch --quiet origin && git checkout --quiet "$2"; }
git submodule update --init --recursive --quiet
# Ghostty's zig packages, fetched up front so a Codeberg-hosted one comes from its GitHub mirror
# where Codeberg refuses the box (Daytona's egress IPs get HTTP 429). Not fatal: zig fetches
# whatever is missing itself and reports what it cannot reach.
bash scripts/zig-prefetch.sh src-tauri/vendor/ghostty ||
  echo 'warning: zig package prefetch failed; the ghostty build will fetch them itself'
bun install --frozen-lockfile
bun install --cwd ui --frozen-lockfile
# ui/dist is needed by tauri builds, not by cargo check/test. Keep a failure here
# from blocking the caller's command; a tauri build will report the missing dist itself.
bun run --cwd ui build || echo 'warning: ui build failed; tauri bundles need ui/dist'
# Default features link LGPL FFmpeg via .cargo/config.toml's relative FFMPEG_DIR, so a
# default-features cargo build needs this SDK. --no-default-features builds do not.
bun scripts/fetch-ffmpeg.mjs || echo 'warning: no FFmpeg SDK; default-features cargo builds will fail'
# Every Ferryx build compiles through sccache (AGENTS.md). A box has no S3 credentials unless
# its caller ships them (build-remote.sh does, through scripts/sccache/ensure-host.sh), so this
# alone gives it the local disk cache. A setup failure fails the provisioning.
FERRYX_SCCACHE_PROBE=0 sh scripts/sccache/install-host.sh
