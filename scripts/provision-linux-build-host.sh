#!/usr/bin/env bash
# Provision a Linux box as a Ferryx build host (idempotent): Arch/Omarchy via pacman and
# Ubuntu/Debian via apt are both supported.
#
# Run it on the target host, not on the Mac:
#   ssh omarchy2 'bash -s' < scripts/provision-linux-build-host.sh
#
# It installs the same toolchain the other Ferryx Linux hosts use and leaves a canonical
# clone plus a shared worktree root. Those two paths come from scripts/host-paths.sh so no
# real path is hardcoded here; override with FERRYX_CANONICAL_ROOT (the canonical clone itself,
# not its parent) / FERRYX_WORKTREE_ROOT / FERRYX_TARGET_DIR.
#
# FERRYX_PROVISION_ANDROID=1 also installs what an Android build of native-app/ needs (about 5 GB);
# FERRYX_PROVISION_ANDROID=only installs just that, without sudo and without touching anything else:
#   ssh omarchy2 'FERRYX_PROVISION_ANDROID=only bash -s' < scripts/provision-linux-build-host.sh
set -euo pipefail

log() { printf '[provision] %s\n' "$*"; }

# JDK, Android SDK and NDK, all in this user's home. A build uses them through
# ~/tools/android-env.sh; no shell profile and no system package changes. The versions are the ones
# React Native 0.88 pins (gradle/libs.versions.toml), and JDK 17 is what Expo SDK 58 asks for.
provision_android() {
  local jdk="$HOME/tools/jdk-17.0.21.1+2" sdk="$HOME/Android/Sdk" work
  if [ "$(uname -m)" != x86_64 ]; then
    log "Google ships the Android build tools and NDK for x86_64 Linux only: no Android toolchain on $(uname -m)"
    return 1
  fi
  mkdir -p "$HOME/tools" "$sdk/cmdline-tools"
  work=$(mktemp -d "$HOME/tools/.android.XXXXXX")
  if [ ! -x "$jdk/bin/javac" ]; then
    log "installing Temurin JDK 17.0.21.1"
    curl -fsSLo "$work/jdk.tar.gz" 'https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17.0.21.1%2B2/OpenJDK17U-jdk_x64_linux_hotspot_17.0.21.1_2.tar.gz'
    echo "0b0ac5eab6db6abaec68c9913bcddb31321e5da411c45073d520d9c125e6f7b4  $work/jdk.tar.gz" | sha256sum -c - >/dev/null
    mkdir "$work/jdk"
    tar -xzf "$work/jdk.tar.gz" -C "$work/jdk" --strip-components=1
    rm -rf "$jdk"
    mv "$work/jdk" "$jdk"
  fi
  if [ ! -x "$sdk/cmdline-tools/24.0/bin/sdkmanager" ]; then
    log "installing the Android command-line tools 24.0"
    curl -fsSLo "$work/tools.zip" https://dl.google.com/android/repository/commandlinetools-linux-17093898_latest.zip
    echo "004febf4fc1c08a429c3a8bb9811ce5b48c69652  $work/tools.zip" | sha1sum -c - >/dev/null
    unzip -q "$work/tools.zip" -d "$work"
    rm -rf "$sdk/cmdline-tools/24.0"
    mv "$work/cmdline-tools" "$sdk/cmdline-tools/24.0"
  fi
  rm -rf "$work"
  log "installing the Android SDK packages"
  # `yes` ends on a closed pipe, which pipefail would report as a failure.
  { yes 2>/dev/null || true; } | JAVA_HOME="$jdk" "$sdk/cmdline-tools/24.0/bin/sdkmanager" --sdk_root="$sdk" --licenses >/dev/null
  JAVA_HOME="$jdk" "$sdk/cmdline-tools/24.0/bin/sdkmanager" --sdk_root="$sdk" --install \
    platform-tools 'platforms;android-37.0' 'build-tools;37.0.0' 'ndk;27.1.12297006' 'cmake;3.22.1' >/dev/null
  printf 'export JAVA_HOME=%q ANDROID_HOME=%q\nexport PATH="$JAVA_HOME/bin:$ANDROID_HOME/platform-tools:$PATH"\n' \
    "$jdk" "$sdk" > "$HOME/tools/android-env.sh"
  log "android: $("$jdk/bin/java" -version 2>&1 | head -n1); $(ls "$sdk/platforms" "$sdk/build-tools" "$sdk/ndk" "$sdk/cmake" | grep -v ':$' | xargs)"
}

case "${FERRYX_PROVISION_ANDROID:-0}" in
  0|1) ;;
  only) provision_android; exit ;;
  *) log "FERRYX_PROVISION_ANDROID must be 0, 1 or only"; exit 2 ;;
esac

# host-paths.sh wants to run from the repo it describes. During provisioning the clone may
# not exist yet, so resolve the roots from the override or the platform default instead:
# the helper's own derivation is exactly what we fall back to here.
HOST_PATHS_BIN="${HOST_PATHS_BIN:-$(dirname "$(readlink -f "$0")")/host-paths.sh}"
if [ -x "$HOST_PATHS_BIN" ]; then
  CANONICAL=$("$HOST_PATHS_BIN" canonical)
  WORKTREE_ROOT=$("$HOST_PATHS_BIN" worktree-root)
  TARGET_DIR=$("$HOST_PATHS_BIN" target)
else
  CANONICAL="${FERRYX_CANONICAL_ROOT:-$HOME/code/ferryx}"
  WORKTREE_ROOT="${FERRYX_WORKTREE_ROOT:-$HOME/code/ferryx-wt}"
  TARGET_DIR="${FERRYX_TARGET_DIR:-$WORKTREE_ROOT/.target}"
fi
log "canonical clone: $CANONICAL"
log "worktree root:   $WORKTREE_ROOT"
log "cargo target:    $TARGET_DIR"

SUDO=""
if [ "$(id -u)" -ne 0 ]; then
  if sudo -n true 2>/dev/null; then
    SUDO="sudo -n"
  elif [ -t 0 ]; then
    # A fresh Omarchy install has no NOPASSWD rule; an interactive run may prompt normally.
    log "no passwordless sudo: will prompt once for the package steps"
    sudo -v || { log "sudo failed"; exit 1; }
    SUDO="sudo"
  else
    log "sudo needs a password and this run is non-interactive"
    log "re-run it as: ssh -t omarchy2 'bash -s' < $0"
    exit 1
  fi
fi

# Two package managers are supported: pacman (Arch/Omarchy) and apt (Ubuntu/Debian). Everything
# after the package step is distro-independent, so the difference is confined to the first
# section. Refuse anything else up front rather than failing halfway with a confusing error.
if command -v pacman >/dev/null 2>&1; then
  PKG_MANAGER=pacman
elif command -v apt-get >/dev/null 2>&1; then
  PKG_MANAGER=apt
else
  log "neither pacman nor apt-get found: this provisioner supports Arch/Omarchy and Ubuntu"
  log "uname: $(uname -sm)"
  if [ -r /etc/os-release ]; then
    log "os-release: $(. /etc/os-release && printf '%s %s' "${NAME:-?}" "${VERSION_ID:-}")"
  fi
  exit 2
fi
log "package manager: $PKG_MANAGER"

# 1. Native dependencies. These mirror the Linux list in .github/workflows/build-test.yml, in
#    each distro's package names.
PACMAN_PKGS=(
  base-devel curl wget file git rsync unzip xz zstd jq patchelf pkgconf cmake
  clang llvm meson ninja
  gtk3 webkit2gtk-4.1 libayatana-appindicator librsvg
  alsa-lib pipewire libpipewire wireplumber pipewire-pulse dbus libva libdrm mesa
  libxcb libx11 libxext libxrandr libxfixes libxtst libxi libevdev systemd-libs
  sqlite openssl xdotool
  mold
  ttf-dejavu noto-fonts-emoji
)
log "installing native dependencies"
# APT_PKGS mirrors the Linux list in .github/workflows/build-test.yml, plus the tools a build
# host needs that the CI image happens to ship already (git, rsync, jq, cmake, pkg-config,
# xz/unzip). libwebkit2gtk-4.1-dev pulls in the gtk3 headers, exactly as it does in CI.
# meson + ninja build the bundled libwebrtc-audio-processing (ferryx-rd-render feature
# `voice-processing`); on macOS that is `brew install meson ninja`, on Windows
# `pip install meson ninja` (scripts/farm-test/lib.sh ensure_voice_build_tools does both).
APT_PKGS=(
  build-essential pkg-config curl wget file git rsync unzip xz-utils zstd jq patchelf cmake
  clang libclang-dev mold meson ninja-build
  libwebkit2gtk-4.1-dev libxdo-dev libssl-dev
  libayatana-appindicator3-dev librsvg2-dev
  libasound2-dev libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev
  pipewire pipewire-bin wireplumber pipewire-pulse
  libva-dev libdrm-dev libgbm-dev libegl-dev libgl-dev
  libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev libxcb-xfixes0-dev
  libx11-dev libxext-dev libxrandr-dev libxfixes-dev libxtst-dev libxi-dev
  libevdev-dev libudev-dev
  fonts-dejavu-core fonts-noto-color-emoji
)
if [ "$PKG_MANAGER" = apt ]; then
  # A fresh Ubuntu VM runs apt from cloud-init at boot; installing while it holds the dpkg
  # lock fails with "Could not get lock". Wait for cloud-init and any running apt to finish.
  # pgrep rather than fuser: psmisc is not guaranteed to be installed.
  command -v cloud-init >/dev/null 2>&1 && $SUDO cloud-init status --wait >/dev/null 2>&1 || true
  waited=0
  # -f matches the whole command line; -x would demand an exact full-line match and never fire.
  while pgrep -f "^(/usr/bin/)?(apt|apt-get|dpkg|unattended-upgr)" >/dev/null 2>&1; do
    [ "$waited" -ge 300 ] && { log "apt still busy after 300s"; break; }
    sleep 5; waited=$((waited + 5))
  done
  $SUDO apt-get update -qq
  $SUDO apt-get install -y -qq --no-install-recommends "${APT_PKGS[@]}"

  # The libspa crate binds spa_video_info_raw, which grew a `flags` field and changed
  # `modifier` to u64 in pipewire 1.x. Ubuntu 22.04 ships 0.3.48, so the build fails with
  # E0560/E0609/E0308 unless the 1.x headers are present. CI pins ubuntu-24.04 for the same
  # reason; this makes jammy reach an equivalent header version.
  # The release comes from libpipewire-0.3.pc: libspa-0.2.pc reports the SPA API version
  # ("0.2" on Ubuntu 24.04, whose pipewire is 1.0.5), which always read as pre-1.x.
  if [ "${SKIP_PIPEWIRE_UPGRADE:-0}" != "1" ]; then
    pw_version=$(pkg-config --modversion libpipewire-0.3 2>/dev/null || true)
    if [ -n "$pw_version" ] && [ "${pw_version%%.*}" -lt 1 ]; then
      log "pipewire is $pw_version; installing pipewire 1.x headers"
      # Minimal and cloud images ship without add-apt-repository.
      $SUDO apt-get install -y -qq --no-install-recommends software-properties-common
      $SUDO add-apt-repository -y ppa:pipewire-debian/pipewire-upstream >/dev/null
      $SUDO apt-get update -qq
      $SUDO apt-get install -y -qq --no-install-recommends libspa-0.2-dev libpipewire-0.3-dev
    fi
  fi

  # webrtc-audio-processing's meson.build needs meson >= 0.63 and Ubuntu 22.04 ships 0.61: take a
  # newer one from PyPI into a venv (PEP 668 refuses system pip) and link it ahead of /usr/bin.
  meson_version=$(meson --version 2>/dev/null || echo 0)
  if [ "$(printf '%s\n' 0.63 "$meson_version" | sort -V | head -n1)" != 0.63 ]; then
    log "meson is $meson_version; installing meson >= 0.63 from PyPI"
    $SUDO apt-get install -y -qq --no-install-recommends python3-venv
    $SUDO python3 -m venv /opt/ferryx-meson
    $SUDO /opt/ferryx-meson/bin/pip install --quiet --upgrade 'meson>=0.63'
    $SUDO ln -sf /opt/ferryx-meson/bin/meson /usr/local/bin/meson
  fi
else
  # A partial upgrade (`pacman -Sy <pkgs>`) breaks Arch's rolling-release dependency
  # invariants - pipewire/systemd version pins reject it. Do the full upgrade the distro
  # expects, then add what is missing. SKIP_SYSTEM_UPGRADE=1 skips the upgrade for a host
  # that is already current.
  if [ "${SKIP_SYSTEM_UPGRADE:-0}" != "1" ]; then
    log "upgrading the system (pacman -Syu)"
    $SUDO pacman -Syu --needed --noconfirm
  fi
  $SUDO pacman -S --needed --noconfirm "${PACMAN_PKGS[@]}"
fi

# bindgen writes its output into the cargo target dir and cargo does not treat a header
# version change as an input, so a host whose libspa headers were upgraded keeps compiling
# against stale bindings until those artifacts are dropped. This bit us once on jammy:
# the headers had `flags`, the cached bindings did not.
if [ -d "${CARGO_TARGET_DIR:-$HOME/code/ferryx-wt/.target}" ]; then
  log "dropping cached libspa bindings (headers may have changed)"
  rm -rf "${CARGO_TARGET_DIR:-$HOME/code/ferryx-wt/.target}"/debug/build/libspa-sys-* \
         "${CARGO_TARGET_DIR:-$HOME/code/ferryx-wt/.target}"/debug/.fingerprint/libspa-sys-* 2>/dev/null || true
fi

# 2. Rust toolchain (rustup): the rustc rust-toolchain.toml pins, so every host shares sccache entries.
if [ ! -x "$HOME/.cargo/bin/rustup" ]; then
  log "installing rustup"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
    sh -s -- -y --default-toolchain 1.100.1 --component clippy --component rustfmt --no-modify-path
fi
if ! "$HOME/.cargo/bin/rustup" toolchain list | grep -q '^1\.100\.1'; then
  log "installing rust 1.100.1"
  "$HOME/.cargo/bin/rustup" toolchain install 1.100.1 --component clippy --component rustfmt
fi
"$HOME/.cargo/bin/rustup" default 1.100.1 >/dev/null
# rust-objcopy for the bundled webrtc-audio-processing build (rust-toolchain.toml lists it too).
"$HOME/.cargo/bin/rustup" component add --toolchain 1.100.1 llvm-tools >/dev/null
# Static musl Linux targets for thin headless CLI artifacts (ferryx-cli-linux-amd64-headless, ferryx-cli-linux-arm64).
"$HOME/.cargo/bin/rustup" target add --toolchain 1.100.1 x86_64-unknown-linux-musl aarch64-unknown-linux-musl >/dev/null
# The installers only edit shell rc files, which a non-interactive SSH session never
# sources; put the toolchains on this script's PATH explicitly.
export PATH="$HOME/.cargo/bin:$PATH"

case "$(uname -m)" in
  x86_64)  ZIG_ARCH=x86_64; RUST_TARGET=x86_64-unknown-linux-gnu ;;
  aarch64) ZIG_ARCH=aarch64; RUST_TARGET=aarch64-unknown-linux-gnu ;;
  *) log "unsupported architecture $(uname -m)"; exit 1 ;;
esac

# 2b. Fast Linux linking (clang + mold) and sccache-friendly cargo defaults.
CARGO_CFG="${CARGO_HOME:-$HOME/.cargo}/config.toml"
mkdir -p "$(dirname "$CARGO_CFG")"
if command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
  if [ ! -f "$CARGO_CFG" ] || ! grep -q 'fuse-ld=mold' "$CARGO_CFG"; then
    log "configuring fast linker (clang + mold) in $CARGO_CFG"
    cat >> "$CARGO_CFG" <<EOF

[target.$RUST_TARGET]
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

# 2c. cargo-nextest (process-per-test parallel Rust test runner).
NEXTEST_VER=0.9.154
if ! command -v cargo-nextest >/dev/null 2>&1; then
  log "installing cargo-nextest $NEXTEST_VER for $RUST_TARGET"
  mkdir -p "$HOME/.cargo/bin"
  curl -fsSL "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$NEXTEST_VER/cargo-nextest-$NEXTEST_VER-$RUST_TARGET.tar.gz" \
    | tar -xz -C "$HOME/.cargo/bin" || log "warning: cargo-nextest install failed; tests will fall back to cargo test"
  chmod +x "$HOME/.cargo/bin/cargo-nextest" 2>/dev/null || true
fi

# 3. Bun (all JS/TS work goes through bun).
if ! command -v bun >/dev/null 2>&1; then
  log "installing bun"
  curl -fsSL https://bun.sh/install | bash
fi
export PATH="$HOME/.bun/bin:$PATH"
command -v bun >/dev/null 2>&1 || { log "bun is not on PATH after install"; exit 1; }

# 4. Zig 0.17.0 - the pinned Ghostty submodule refuses any other version.
ZIG_DIR="$HOME/tools/zig-$ZIG_ARCH-linux-0.17.0"
if ! { command -v zig >/dev/null 2>&1 && [ "$(zig version)" = "0.17.0" ]; }; then
  log "installing zig 0.17.0 for $ZIG_ARCH"
  mkdir -p "$HOME/tools"
  if [ ! -x "$ZIG_DIR/zig" ]; then
    curl -fL "https://ziglang.org/download/0.17.0/zig-$ZIG_ARCH-linux-0.17.0.tar.xz" |
      tar xJ -C "$HOME/tools"
  fi
  $SUDO ln -sfn "$ZIG_DIR/zig" /usr/local/bin/zig
fi

# 5. Canonical clone and the shared worktree root.
if [ ! -d "$CANONICAL/.git" ]; then
  log "cloning canonical repository"
  mkdir -p "$(dirname "$CANONICAL")"
  git clone https://github.com/Indosaram/ferryx.git "$CANONICAL"
fi
mkdir -p "$TARGET_DIR"
git -C "$CANONICAL" worktree prune

# 5a. sccache: every Ferryx build compiles through it (AGENTS.md). install-host.sh wires
#     ~/.local/bin/sccache-wrap into cargo's config and fails if it cannot. The shared cache's
#     token (s3.env, Cloudflare R2) is a secret kept off the repo: the first scripts/build-remote.sh
#     run on this host ships it from the Mac; until then the wrapper uses the local disk cache.
log "installing sccache"
FERRYX_SCCACHE_PROBE=0 sh "$CANONICAL/scripts/sccache/install-host.sh"

# 5b. Sleep inhibition for a headless daemon. Outside an active seat session logind asks polkit
#     before it grants a sleep block inhibitor, and the default policy refuses, so a phone
#     attached to this host could not keep it awake. Install the same polkit rule the .deb/.rpm
#     ship and put this user in the group it names (effective from the next login).
#     polkit < 0.106 reads the .pkla local-authority grant instead of the JavaScript rule.
SLEEP_RULE="$CANONICAL/src-tauri/packaging/linux/50-ferryx-sleep-inhibit.rules"
SLEEP_PKLA="$CANONICAL/src-tauri/packaging/linux/50-ferryx-sleep-inhibit.pkla"
if [ -f "$SLEEP_RULE" ] && [ -f "$SLEEP_PKLA" ] && [ -d /usr/share/polkit-1 ]; then
  log "installing the Ferryx sleep-inhibit polkit rule"
  $SUDO install -D -m 0644 "$SLEEP_RULE" /usr/share/polkit-1/rules.d/50-ferryx-sleep-inhibit.rules
  $SUDO install -D -m 0644 "$SLEEP_PKLA" \
    /var/lib/polkit-1/localauthority/10-vendor.d/50-ferryx-sleep-inhibit.pkla
  $SUDO groupadd -f -r ferryx
  if [ "$(id -u)" -ne 0 ]; then
    $SUDO usermod -a -G ferryx "$(id -un)"
  fi
else
  log "no polkit or no $SLEEP_RULE: a headless daemon here cannot block system sleep"
fi

log "toolchain: $(rustc --version 2>/dev/null || echo 'rustc missing') | $(bun --version 2>/dev/null || echo 'bun missing') | zig $(zig version 2>/dev/null || echo missing)"

# 6. Checkout preparation: the Ghostty submodule, the pinned LGPL FFmpeg SDK and the UI
#    dependencies are all gitignored artifacts a fresh clone does not have, and a
#    src-tauri build fails without them.
log "preparing the canonical checkout"
git -C "$CANONICAL" submodule update --init --depth 1 src-tauri/vendor/ghostty ||
  git -C "$CANONICAL" submodule update --init src-tauri/vendor/ghostty
# Ghostty's zig packages, fetched up front so a Codeberg-hosted one can come from its GitHub
# mirror where Codeberg refuses this host (see scripts/zig-prefetch.sh). A failure here is
# not fatal: zig fetches whatever is missing itself and reports what it cannot reach.
( cd "$CANONICAL" && bash scripts/zig-prefetch.sh src-tauri/vendor/ghostty ) ||
  log "warning: zig package prefetch failed; the ghostty build will fetch them itself"
# pin.json only ships an SDK for x86_64-unknown-linux-gnu. On any other Linux arch the
# default `remote-desktop` feature has no prebuilt FFmpeg, so record that and let builds
# use --no-default-features instead of failing the whole provisioner.
if ( cd "$CANONICAL" && bun -e 'const p=require("./src-tauri/resources/ffmpeg/pin.json");process.exit(p.sdk.assets[process.argv[1]]?0:1)' "$RUST_TARGET" ); then
  ( cd "$CANONICAL" && bun scripts/fetch-ffmpeg.mjs --target "$RUST_TARGET" )
else
  log "no pinned FFmpeg SDK for $RUST_TARGET: src-tauri builds must pass --no-default-features"
  # And that headless path is itself broken on origin/main (E0433: hub_runtime::seed calls the
  # cfg-gated ferryx_hub::meta::omo_client). Fixed by PR #42 / commit 9bdbf316c; until that is
  # merged into the clone below, a --no-default-features build of src-tauri will not compile.
  log "note: --no-default-features needs the headless fix from PR #42 (E0433 otherwise)"
  NO_DEFAULT_FEATURES=1
fi
( cd "$CANONICAL/ui" && bun install --frozen-lockfile )
# `src-tauri/build.rs` embeds `../ui/dist` as a Tauri resource, so a default-feature
# `cargo check` of the desktop crate fails before compiling a single crate without it.
( cd "$CANONICAL/ui" && bun run build )

# 7. A detached-job runner. Long cargo jobs die with the SSH session, so every build/test
#    goes through systemd-run and terminates with a TPI-DONE sentinel line.
#    A headless cloud VM has no login session, so its user systemd manager is not running and
#    `systemd-run --user` would fail with "Failed to connect to bus". Lingering keeps that
#    manager alive across logins; the runtime dir is set explicitly for the same reason.
$SUDO loginctl enable-linger "$(id -un)" 2>/dev/null || log "loginctl enable-linger failed; fx-run may not work"
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
mkdir -p "$HOME/bin" "$WORKTREE_ROOT/.evidence"
{
printf '#!/usr/bin/env bash\n'
printf 'default_root=%q\ndefault_target=%q\n' "$WORKTREE_ROOT" "$TARGET_DIR"
cat <<'RUNNER'
# fx-run <slug> <name> <command...>
# Runs the command inside ~/code/ferryx-wt/<slug> as a systemd user unit, so it survives the
# SSH session. The log always ends with "TPI-DONE <name> EXIT=<rc>"; read that line to learn
# the outcome instead of polling the process table.
set -euo pipefail
slug="$1"; name="$2"; shift 2
root="${FERRYX_WORKTREE_ROOT:-$default_root}"
target_dir="${FERRYX_TARGET_DIR:-$default_target}"
dir="$root/$slug"
[ -d "$dir" ] || { echo "no worktree $dir" >&2; exit 2; }
logdir="$root/.evidence/$slug"; mkdir -p "$logdir"
log="$logdir/$name.log"
inner="$logdir/$name.sh"
{
  echo '#!/usr/bin/env bash'
  echo 'rc=0'
  echo '{'
  printf '%q ' "$@"
  echo
  echo '} || rc=$?'
  printf 'echo "TPI-DONE %s EXIT=$rc"\n' "$name"
  echo 'exit $rc'
} > "$inner"
unit="fx-$slug-$name"
# A systemd user unit does not inherit an interactive shell's PATH, so cargo/bun would be
# invisible to the job. Pin the toolchain directories into the unit environment.
unit_path="$HOME/.cargo/bin:$HOME/.bun/bin:/usr/local/bin:/usr/bin:/bin"
systemd-run --user --unit="$unit" --collect --working-directory="$dir" \
  -p StandardOutput=append:"$log" -p StandardError=append:"$log" \
  --setenv=CARGO_TARGET_DIR="$target_dir" \
  --setenv=PATH="$unit_path" --setenv=HOME="$HOME" \
  /bin/bash "$inner" >/dev/null
echo "unit=$unit log=$log"
RUNNER
} > "$HOME/bin/fx-run"
chmod +x "$HOME/bin/fx-run"

# 8. Disk janitor. Shared cargo targets grow past the picker's 15 GB free-disk floor within
#    days; a user timer prunes stale incremental/build units, /tmp scratch and idle worktrees
#    every 2 hours (see scripts/ferryx-disk-janitor.sh for the exact rules). It is copied, not
#    linked, so whatever branch the canonical clone is on later does not change it.
JANITOR_SRC="$CANONICAL/scripts/ferryx-disk-janitor.sh"
JANITOR_INSTALLER="$CANONICAL/scripts/lib/install-disk-janitor.sh"
if [ -f "$JANITOR_SRC" ] && [ -f "$JANITOR_INSTALLER" ]; then
  log "installing the disk janitor timer"
  sh "$JANITOR_INSTALLER" "$JANITOR_SRC" "$CANONICAL" "$WORKTREE_ROOT" "$TARGET_DIR" ||
    log "could not install ferryx-disk-janitor.timer; the disk will fill without it"
else
  log "no $JANITOR_SRC in the canonical clone yet: disk janitor not installed"
fi

# 9. The Android toolchain for native-app/, on request.
if [ "${FERRYX_PROVISION_ANDROID:-0}" = 1 ]; then provision_android; fi

log "arch=$ZIG_ARCH rust-target=$RUST_TARGET no-default-features=${NO_DEFAULT_FEATURES:-0}"
# 10. A first-build smoke test is deliberately NOT run here: it needs a worktree, and the
#    build-host rule keeps worktrees out of this script's scope. See AGENTS.md.
log "done"
