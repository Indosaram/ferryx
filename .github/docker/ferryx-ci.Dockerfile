# Pre-baked Linux CI & farm-test image for Ferryx (ubuntu-24.04, x86_64).
# Eliminates 40-70s of per-runner apt-get + rustup + Zig + Bun + sccache + cargo-nextest
# provisioning on every GitHub Actions job while matching Linux build hosts' exact linker
# (clang + mold) and Rust toolchain (1.100.1) so R2 sccache keys stay 100% shared.
FROM ubuntu:24.04

LABEL org.opencontainers.image.source="https://github.com/Indosaram/ferryx" \
      org.opencontainers.image.description="Pre-baked Ubuntu 24.04 CI toolchain image for Ferryx" \
      org.opencontainers.image.licenses="MIT"

ARG RUST_TOOLCHAIN=1.100.1
ARG ZIG_VERSION=0.17.0
ARG SCCACHE_VERSION=0.21.0
ARG NEXTEST_VERSION=0.9.154

ENV DEBIAN_FRONTEND=noninteractive \
    FERRYX_CI_IMAGE=1 \
    RUSTUP_HOME=/usr/local/rustup \
    PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"

RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends \
      build-essential pkg-config curl wget file git rsync unzip xz-utils zstd jq patchelf cmake \
      ca-certificates sudo iproute2 time python3 nodejs \
      clang libclang-dev mold meson ninja-build \
      libwebkit2gtk-4.1-dev libxdo-dev libssl-dev \
      libayatana-appindicator3-dev librsvg2-dev libasound2-dev \
      libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev dbus \
      pipewire pipewire-bin wireplumber pipewire-pulse \
      libva-dev libdrm-dev libgbm-dev libegl-dev libgl-dev \
      libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev libxcb-xfixes0-dev \
      libx11-dev libxext-dev libxrandr-dev libxfixes-dev libxtst-dev libxi-dev xvfb \
      libevdev-dev libudev-dev libnss3 \
      libavutil-dev libavcodec-dev libavformat-dev libavfilter-dev \
      libswscale-dev libswresample-dev libavdevice-dev \
      fonts-dejavu-core fonts-noto-color-emoji \
      openssh-client openssh-server \
    && mkdir -p /run/sshd \
    && for d in /usr/include/*-linux-gnu*/libav* /usr/include/*-linux-gnu*/libsw*; do \
         [ -e "$d" ] || continue; \
         b=$(basename "$d"); \
         [ -e "/usr/include/$b" ] || ln -s "$d" "/usr/include/$b"; \
       done \
    && rm -rf /var/lib/apt/lists/* /var/cache/apt/archives/* /usr/share/doc/* /usr/share/man/* /usr/share/info/* \
    && git config --system --add safe.directory '*'

# Pinned Rust toolchain (rust-toolchain.toml) accessible to any container user.
# CARGO_HOME is scoped to the install step only so runtime Cargo uses $HOME/.cargo
# (writable in GHA containers and matching actions/cache@v4 cargo-reg-v1 paths).
RUN CARGO_HOME=/usr/local/cargo curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | CARGO_HOME=/usr/local/cargo sh -s -- -y --profile minimal --default-toolchain "${RUST_TOOLCHAIN}" \
        --component clippy --component rustfmt --component llvm-tools --no-modify-path \
    && rm -rf /usr/local/rustup/downloads /usr/local/rustup/tmp \
    && chmod -R a+rX /usr/local/rustup /usr/local/cargo

# Pinned Zig 0.17.0 (required by src-tauri/vendor/ghostty).
RUN curl -fsSL "https://ziglang.org/download/${ZIG_VERSION}/zig-x86_64-linux-${ZIG_VERSION}.tar.xz" \
      | tar -xJ -C /usr/local \
    && rm -rf "/usr/local/zig-x86_64-linux-${ZIG_VERSION}/doc" \
    && ln -sfn "/usr/local/zig-x86_64-linux-${ZIG_VERSION}/zig" /usr/local/bin/zig

# Bun runtime (system-wide). Pass BUN_INSTALL to the piped bash, not curl.
RUN curl -fsSL https://bun.sh/install | BUN_INSTALL=/usr/local bash \
    && chmod a+rx /usr/local/bin/bun /usr/local/bin/bunx

# Pinned sccache 0.21.0 and cargo-nextest.
RUN curl -fsSL "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
      | tar -xz -C /usr/local/bin --strip-components=1 "sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl/sccache" \
    && chmod +x /usr/local/bin/sccache \
    && curl -fsSL "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST_VERSION}/cargo-nextest-${NEXTEST_VERSION}-x86_64-unknown-linux-gnu.tar.gz" \
      | tar -xz -C /usr/local/bin \
    && chmod +x /usr/local/bin/cargo-nextest

RUN rustc --version && cargo --version && zig version && bun --version && node --version \
    && mold --version && sccache --version && cargo-nextest --version \
    && dbus-daemon --version && command -v Xvfb && command -v sshd
