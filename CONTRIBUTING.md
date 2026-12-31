# Contributing to Ferryx

Thanks for helping. Before you open a pull request:

1. **Licensing (MIT inbound = outbound).** Ferryx is open source under the OSI-approved
   [MIT License](LICENSE). Going forward, contributions are accepted under the MIT License
   (inbound = outbound) and no separate CLA signature is required; see [`CLA.md`](CLA.md) for the
   historical CLA notice and [`TRADEMARK.md`](TRADEMARK.md) for brand guidelines.
2. **Read `AGENTS.md`.** It lists the project conventions and the patterns that are not accepted.
3. **Describe the user-visible result** in the pull request and how you checked it.

Ferryx is open source under the [MIT License](LICENSE). Branding and official hosted service marks
are covered separately in [`TRADEMARK.md`](TRADEMARK.md).

## Build prerequisites

- [Bun](https://bun.sh/) 1.4+, the only JavaScript runtime the build uses; Node.js is not needed
- [Rust](https://www.rust-lang.org/tools/install) through rustup: `rust-toolchain.toml` pins 1.100.1 and rustup installs it on first use (`src-tauri` needs at least 1.93)
- [Zig](https://ziglang.org/download/) exactly 0.17.0, for the pinned Ghostty build. Use the Zig download page: `brew install zig` and other package managers install whichever version they carry now, and the build refuses any other version. Check `zig version`, or set `ZIG` to the path of a 0.17.0 binary
- [Tauri CLI v2](https://v2.tauri.app/start/prerequisites/)
- For the desktop app's bundled audio libraries: CMake, pkg-config, [Meson](https://mesonbuild.com/) 0.63+, Ninja, and on macOS and Linux the `llvm-tools` Rust component (`rustup component add llvm-tools`, run inside the checkout so it goes to the pinned toolchain)
- On Windows: the Visual Studio C++ build tools, used from an x64 developer prompt; a short cargo target directory (`CARGO_TARGET_DIR=C:\t`); `cp` on `PATH` (Git for Windows has it in `usr\bin`); and LLVM (`libclang`, for the FFmpeg bindings; set `LIBCLANG_PATH` if it is not found)

On Linux, install the GTK 3, WebKitGTK 4.1, and other system libraries required by
[Tauri](https://v2.tauri.app/start/prerequisites/) before compiling the desktop binary, plus the
audio build tools and remote desktop headers in the README's
[Linux package list](README.md#prerequisites).

The headless binaries need none of those libraries and no FFmpeg. `ferryx-cli` still needs Zig and
the Ghostty submodule; the standalone servers, which live in their own crates, do not:

```bash
cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --bin ferryx-cli
cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --bin ferryx-relay
cargo build --manifest-path crates/ferryx-account/Cargo.toml --release --bin ferryx-account
```

Add `--features cli-full` to the `ferryx-cli` command for the supervisor hub, mail, calendar and
cloud commands.

Building on a throwaway Linux sandbox (Manus task VM over Tailscale, crates.io unreachable) is
covered in [docs/MANUS_SANDBOX_BUILD.md](docs/MANUS_SANDBOX_BUILD.md): machine spec, the Zig and
Ghostty prerequisites, the `cargo vendor` transfer, and the disk budget.

Clone and install:

```bash
git clone https://github.com/Indosaram/ferryx.git
cd ferryx
git submodule update --init --recursive
bun install
bun install --cwd ui
bun install --cwd site
```

Fetch the pinned LGPL FFmpeg 9 SDK that the default `remote-desktop` feature links (no system
FFmpeg needed; `cargo tauri dev`/`build` also run this):

```bash
bun scripts/fetch-ffmpeg.mjs
```

Prebuilt SDKs exist for `x86_64-unknown-linux-gnu`, `universal-apple-darwin` (used on every Mac) and
`x86_64-pc-windows-msvc` only. On any other target the fetch fails: build FFmpeg 9 with
`scripts/build-ffmpeg-lgpl.sh <new prefix> <new build dir>` (absolute paths) and set `FFMPEG_DIR` to
the prefix. The FFmpeg details in the [README](README.md#clone-fetch-ffmpeg-and-run) say more.

The build-host rules in `AGENTS.md` (`scripts/build-remote.sh`, no cargo on the MacBook, sccache) are
for the maintainer's own machines and the agents working on them. On your own computer, run the
commands here directly.

## Tests

JavaScript and TypeScript run on Bun only: use `bun install`, `bun run`, `bun test`, and `bunx`,
never `node`, `npx`, or `npm`.

```bash
# Frontend build and tests
bun run --cwd ui build
bun run --cwd ui test

# Rust core
cargo check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml --test integration cli_help_version::
cargo test --manifest-path src-tauri/Cargo.toml --lib

# Site and docs
BASE_URL=/ bun run --cwd site build
```

Contributions are accepted under the [MIT License](LICENSE) (inbound = outbound). See
[`CLA.md`](CLA.md) for the historical CLA notice and [`TRADEMARK.md`](TRADEMARK.md) for trademark
guidelines.
