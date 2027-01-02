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

- [Bun](https://bun.sh/) 1.1+
- [Rust](https://www.rust-lang.org/) stable (at least 1.82)
- [Node.js](https://nodejs.org/) 20+
- [Zig](https://ziglang.org/download/) 0.17.0 (required for the pinned Ghostty build)
- [Tauri CLI v2](https://v2.tauri.app/start/prerequisites/)

On Linux, install the GTK 3, WebKitGTK 4.1, and other system libraries required by
[Tauri](https://v2.tauri.app/start/prerequisites/) before compiling the desktop binary, plus the
remote desktop headers listed in the README's Linux prerequisites. The headless `ferryx-cli` binary
builds from `src-tauri/Cargo.toml` with `--no-default-features` and needs neither (it currently
needs the three hub features enabled until `hub_runtime::seed` gates its `omo_client` call, so use
`--no-default-features --features hub-slack,hub-discord,hub-voice`). The standalone server binaries
(`ferryx-relay`, `ferryx-account`) live in their own crates (`crates/ferryx-relay/Cargo.toml` and
`crates/ferryx-account/Cargo.toml`) and need neither desktop nor remote desktop libraries.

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
