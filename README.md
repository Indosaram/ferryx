<div align="center">

[English](README.md) | [简体中文](README.zh-CN.md)

<img src="site/public/ferryx-icon.png" alt="Ferryx" width="88" height="88" />

# Ferryx

<p><strong>One window for your coding agents on macOS, Windows, and Linux.</strong></p>

Run Claude Code, Codex, and any CLI agent next to a browser, remote desktop, and email.
Agents keep running after you close the app. Connect remote
Linux machines without SSH and see which tab needs you. Native Rust and libghostty; no Electron.

[**Download**](https://github.com/Indosaram/ferryx/releases/latest) &nbsp;·&nbsp;
[**Website**](https://ferryx.dev/) &nbsp;·&nbsp;
[**Docs**](https://ferryx.dev/docs/introduction/) &nbsp;·&nbsp;
[**Discord**](https://discord.gg/Z2hBkQEHUG)

<img src="site/public/demo.png" alt="Ferryx with Claude Code asking to run the tests, next to the pricing page it changed" width="960" />

<sub>Claude Code in chat view, beside the page it is changing. <a href="https://ferryx.dev/#preview">Try this screen in your browser</a>.</sub>

</div>

---

## Download

| Platform | Package | Link |
| :--- | :--- | :--- |
| **macOS** | Apple Silicon (arm64) DMG, signed and notarized | [`.dmg`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_aarch64.dmg) |
| **Windows** | Microsoft Store (signed; or `winget install --source msstore 9NLHQL5JNLM4`), or x64 installer | [Store](https://apps.microsoft.com/detail/9NLHQL5JNLM4) · [`.exe`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_x64-setup.exe) |
| **Linux** | Portable AppImage (x64) | [`.AppImage`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_amd64.AppImage) |
| **Linux** | Debian / Ubuntu package (x64) | [`.deb`](https://github.com/Indosaram/ferryx/releases/latest/download/Ferryx_amd64.deb) |
| **Headless CLI** | Headless daemon and CLI (Linux x64/arm64, macOS, Windows x64; other targets [build from source](CONTRIBUTING.md#build-prerequisites)) | [`install.sh`](https://relay.ferryx.dev/install.sh), see [Connect a remote machine](#connect-a-remote-machine-no-ssh) |
| **Mobile (iOS & Android)** | Tauri v2 companion (`com.ferryx.mobile`), build from source; App Store & Google Play release pending | [`mobile/README.md`](mobile/README.md) |

Desktop and CLI links resolve to the latest release. The GitHub `.exe` installer (may trigger SmartScreen), `.AppImage`, and `.deb` are unsigned; verify any download against the release's `SHA256SUMS.txt`:

```bash
sha256sum -c SHA256SUMS.txt
```

<details>
<summary>How the headless installer picks its binary</summary>

Local release assembly stages the headless `ferryx-cli` beside the Linux AppImage and `.deb`
(as `ferryx-cli-linux-amd64`) and, when the macOS CLI is present, as `ferryx-cli-darwin-arm64`.
Linux arm64 and Windows x64 get `ferryx-cli-linux-arm64`
and `ferryx-cli-windows-amd64.exe`, built without remote desktop.
The installer resolves a current artifact when the release publishes one and otherwise fails
closed. Intel Macs and other architectures have no prebuilt `ferryx-cli`; the installer exits with code 2 there
and points to the source build. It checks the downloaded `ferryx-cli` against the release's
`SHA256SUMS.txt` and refuses a mismatch.

</details>

## What you get

- **Agents in parallel.** Run Claude Code, Codex, OpenCode, OmO, or any CLI agent in split panes, each in its own Git worktree, launched from the tab bar.
- **Who is waiting on you.** Live per-pane status (working, waiting, idle) drives the tab indicator, desktop notifications, and the unified waiting and approval queue (`InboxPopover` on desktop and `PhoneSupervisorHome` on mobile) so blocked agents surface in one place.
- **Sessions that outlive the window.** A headless Rust PTY daemon owns every terminal and snapshots workspace state automatically. Closing the GUI leaves agents running; reopening it reattaches and replays missed output (stopping the daemon or rebooting the host can still end live PTYs). Session survival, memory footprint, throughput, and upgrade behavior are on the [reliability page](https://ferryx.dev/docs/reliability/).
- **Channel supervisor (Slack & Discord).** The release ships a supervisor that runs agent work from Slack or Discord and checks it before reporting.
- **Remote machines without SSH.** Pair Linux servers, VPSs, and cloud boxes over an outbound-only relay tunnel: no inbound SSH, open ports, or public IP.
- **Your phone as a remote.** Sign in on `MobileChatWorkspace` for structured agent chat, attachment uploads, interactive `question`/`approval`/`plan`/`menu` cards, voice conversation, and swipe navigation between sessions—with a DOM terminal fallback. The native iOS and Android companion (`com.ferryx.mobile`) adds encrypted push notifications, iOS Live Activities with Lock-Screen answers, CarPlay voice, and Android FCM, Live Updates, haptics, and biometrics.
- **Native rendering.** libghostty-vt parses output and Ferryx's own wgpu pipeline renders it. Tauri v2 on the platform WebView; no Electron.
- **Splits that fit the work.** Vertical and horizontal splits, pointer-drag resizing, and tabs you can drag into any pane.

<details>
<summary>Supported built-in agent profiles (16)</summary>

Aider, Antigravity, Claude Code, Cline, Codex, Crush, Cursor CLI, Droid, GitHub Copilot CLI, GJC, Grok, Kimi, OmO, omp, OpenCode, pi.

</details>

The core runs on macOS, Windows, and Linux. Some OS integrations, such as Dock badges and the
transparent native-surface window, remain macOS-first, and Windows renders emoji without color.
The offscreen render benchmark is under [Performance](#performance).

### Connect a remote machine (no SSH)

Ferryx pairs headless Linux servers, VPSs, and cloud instances as machines that own projects.
The relay tunnel is outbound-only, so machines behind NAT or a firewall connect without a public
IP. When both machines can reach each other over UDP, a paired session also moves onto a direct,
end-to-end encrypted QUIC path without dropping the terminal, and falls back to the relay if
that path breaks. The relay stays the baseline; the direct path is opportunistic.

The headless `ferryx-cli` needs no display server and links no GTK, WebKitGTK, or
JavaScriptCore; on Linux it needs only glibc (`libc`, `libm`, `libgcc_s`). Native split panes
and remote Git worktrees run directly on the machine.

```bash
# One-line install on the remote machine (Linux x64/arm64, macOS). It then runs `ferryx-cli up`,
# which prints an approval code for your account and installs a service that keeps the
# daemon running. Add `-s -- --no-up` after `bash` to install the binary only.
curl -fsSL https://relay.ferryx.dev/install.sh | bash
```

To approve the machine, use a computer signed in to Ferryx within 15 minutes: open **Settings >
Remote > Add machine > Approve a machine** and enter the code. Without a terminal (cloud-init, CI,
`ssh host '...'`) the installer skips `ferryx-cli up` and prints the commands below.

<details>
<summary>Manual remote setup (after <code>--no-up</code> or non-interactive install)</summary>

```bash
# Approve from an email link: any phone or computer, no Ferryx app needed. The first command
# waits while you open the link; the second installs the service and starts the daemon.
ferryx-cli account login --email you@example.com
ferryx-cli up

# Or approve in the Ferryx app with the code this prints.
ferryx-cli up

# Or use an install key, with nobody to approve. Copy the key from the command shown under
# Settings > Remote > Add machine > Install command.
FERRYX_INSTALL_KEY=<key> ferryx-cli up --key-env
```

Every command takes `--origin https://your-account-service.example` for your own account service;
the default is `https://relay.ferryx.dev`.

If `ferryx-cli up` exits with code 6, the account is at its machine limit or its remote access is
suspended. To free a slot, open **Settings > Remote** on a signed-in computer and choose **Remove
from account** on a machine you no longer use, or run `ferryx-cli account machines` and
`ferryx-cli account machines remove <id>` on a computer already in the account. Then run
`ferryx-cli up` again. Plans are on the [pricing page](https://ferryx.dev/docs/pricing/).

</details>

To run your own relay instead of the default service, follow the
[self-hosted relay guide](https://ferryx.dev/docs/self-hosted-relay/) for TLS, mail delivery,
machine enrollment, and the separate desktop account and gateway settings. Local-port forwards
for a saved SSH machine are documented in [docs/SSH_TUNNELS.md](docs/SSH_TUNNELS.md).

### After a crash or reboot

The Ferryx background service on the machine that runs your panes restores its tabs, splits and
agent conversations, and opens a fresh shell with a notice where a shell was interrupted. The
limits:

- Running programs do not survive a service crash or an OS reboot, shell commands are not run
  again, and earlier scrollback is not restored.
- macOS and Windows restore after you log in. Linux needs an enabled user service and lingering to
  start at boot; `ferryx-cli service status` reports both.
- Agents the service cannot resume (such as antigravity, opencode and pi) wait until an app is open.
- Project list and order sync across machines only while they are signed in to one account.
- An older app may drop file or browser tabs it cannot show, closes only its own copy of a shared
  pane, and may leave an extra idle shell when it replaces an interrupted one. Other panes showing
  the session it closed disappear the next time the background service starts.
- After rolling back to an older version that then crashes, panes you closed there may return.

## Is Ferryx for you?

Ferryx is a good fit if you:

- run more than one CLI coding agent (for example Claude Code and Codex) on the same repository and want one worktree convention for all of them;
- want agent sessions to keep running after you close the window, and to replay missed output when you come back;
- want to check on or steer a long agent run from your phone;
- want an MIT-licensed open-source workspace you can audit, modify, or self-host for any team size (see the [license FAQ](https://ferryx.dev/docs/license/)).

Ferryx is probably not for you yet if you:

- use a single agent vendor. `claude --worktree` or Codex's built-in worktrees already isolate that vendor's sessions, with less to install;
- need SSO, centrally managed accounts, or a cloud-hosted service. Ferryx does not offer them today;
- need prebuilt Linux or Windows ARM64 desktop binaries. Those are not supported yet (the headless `ferryx-cli` already ships for Linux arm64). Hosts without a GPU adapter fall back to a slower DOM terminal renderer.

## Performance

The figure below is a single offscreen measurement, not a comparison with other terminals.

- Offscreen WGPU render benchmark, 50 frames, 800x480 px: p50 3.10 ms, p95 4.34 ms.
- Hardware: Apple M4 Max (Metal, integrated GPU), macOS.
- Source: [`bench/terminal/evidence/native-wgpu-phase2-summary.md`](bench/terminal/evidence/native-wgpu-phase2-summary.md).

Reproduce the render figure:

```bash
cargo run --manifest-path src-tauri/Cargo.toml \
  --example native_terminal_renderer_poc -- \
  --headless --output bench/terminal/evidence/native-wgpu-phase2-latest.png
```

Run the terminal parser and throughput baseline suite (writes `bench/terminal/evidence/baseline-*`):

```bash
bun run bench/terminal/runner.ts
```

Numbers depend on hardware; run both on your own machine before relying on them.

## Architecture at a glance

An inventory of Ferryx's native Ghostty and Rust components. This is not a performance
benchmark against Electron-based AI IDEs or terminal emulators.

| Architecture component | Ferryx implementation |
| :--- | :--- |
| Terminal parser | libghostty-vt |
| Desktop rendering | WGPU native child surfaces |
| PTY lifecycle | Headless Rust daemon with ring-buffer output replay |
| Embedded browser | Native WebView split-tabs |
| Mobile companion | Tauri v2 iOS/Android companion (`com.ferryx.mobile`) with structured chat, interactive approval cards, DOM terminal fallback, and native push, Live Activities, CarPlay, and biometric bridges |
| Agent supervision | Manifest-driven status detection, notifications, and Slack/Discord supervisor |

## Guides and comparisons

Practical walkthroughs:

- [Running coding agents in parallel](https://ferryx.dev/use-cases/parallel-ai-agents/) — why agents collide in a shared working directory, and how a worktree per agent fixes it
- [Git worktrees in practice](https://ferryx.dev/use-cases/git-worktree-workflow/) — the manual commands, and where the manual flow gets tedious
- [Remote terminal access](https://ferryx.dev/use-cases/remote-terminal-access/) — checking a long run from your phone

Honest comparisons against the alternatives, on architecture and licensing rather than
unmeasured performance claims:

- [Ferryx vs Warp](https://ferryx.dev/compare/warp/)
- [Ferryx vs Wave Terminal](https://ferryx.dev/compare/wave-terminal/)
- [Ferryx vs Conductor](https://ferryx.dev/compare/conductor/)
- [Ferryx vs Crystal / Nimbalyst](https://ferryx.dev/compare/crystal/)
- [Ferryx vs tmux + git worktree](https://ferryx.dev/compare/tmux-git-worktree/)
- [Ferryx and Ghostty](https://ferryx.dev/compare/ghostty/) — Ferryx embeds libghostty-vt; it is not a Ghostty competitor

## Docs and support

- [User guide](https://ferryx.dev/docs/guide/): first run, workspaces and worktrees, panes, remote access, and agents
- [Troubleshooting](https://ferryx.dev/docs/troubleshooting/): guides indexed by symptom
- [Supervisor delivery and backlog](docs/SUPERVISOR_DELIVERY.md): how finished work is reviewed and delivered
- [Privacy declaration](https://ferryx.dev/privacy/)
- [Security policy](SECURITY.md): how to report a vulnerability privately, supported versions, threat model
- [Contributing](CONTRIBUTING.md): build prerequisites, test commands, and the license for contributions
- [Changelog](CHANGELOG.md): changes per release tag
- [Roadmap](ROADMAP.md): what is being worked on now, next, and later
- Questions: [Discord](https://discord.gg/Z2hBkQEHUG)

## Build from source

### Prerequisites

- [Bun](https://bun.sh/) 1.4+, the only JavaScript runtime the build uses; Node.js is not needed
- [Rust](https://www.rust-lang.org/tools/install) through rustup: `rust-toolchain.toml` pins 1.100.1 and rustup installs it on first use (`src-tauri` needs at least 1.93)
- [Zig](https://ziglang.org/download/) exactly 0.17.0, for the pinned Ghostty build. Use the Zig download page: `brew install zig` and other package managers install whichever version they carry now, and the build refuses any other version. Check `zig version`, or set `ZIG` to the path of a 0.17.0 binary
- [Tauri CLI v2](https://v2.tauri.app/start/prerequisites/)
- For the desktop app's bundled audio libraries: CMake, pkg-config, [Meson](https://mesonbuild.com/) 0.63+, Ninja, and on macOS and Linux the `llvm-tools` Rust component (`rustup component add llvm-tools`, run inside the checkout so it goes to the pinned toolchain)
- On Windows: the Visual Studio C++ build tools, used from an x64 developer prompt; a short cargo target directory (`CARGO_TARGET_DIR=C:\t`); `cp` on `PATH` (Git for Windows has it in `usr\bin`); and LLVM (`libclang`, for the FFmpeg bindings; set `LIBCLANG_PATH` if it is not found)

The headless CLI and the relay build without FFmpeg or any desktop system libraries. The CLI still
needs Zig and the Ghostty submodule; the relay does not:

```bash
cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --bin ferryx-cli
cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --bin ferryx-relay
```

<details>
<summary>Linux desktop system libraries (Debian/Ubuntu)</summary>

Before compiling the desktop app on Linux, install the GTK 3, WebKitGTK 4.1, and other system libraries required by [Tauri](https://v2.tauri.app/start/prerequisites/), plus the audio build tools and the headers the built-in remote desktop links:

```bash
sudo apt-get install cmake pkg-config meson ninja-build libasound2-dev \
  clang libclang-dev libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev \
  libva-dev libdrm-dev libgbm-dev libegl-dev libgl-dev libxcb1-dev libxcb-shm0-dev \
  libxcb-randr0-dev libxcb-xfixes0-dev libx11-dev libxext-dev libxrandr-dev libxfixes-dev \
  libxtst-dev libxi-dev libevdev-dev libudev-dev
```

</details>

### Clone, fetch FFmpeg, and run

```bash
git clone https://github.com/Indosaram/ferryx.git
cd ferryx
git submodule update --init --recursive
bun install
bun install --cwd ui
bun install --cwd site
bun scripts/fetch-ffmpeg.mjs   # needed before plain cargo commands in a fresh clone
cd src-tauri && cargo tauri dev
```

<details>
<summary>FFmpeg SDK details &amp; custom builds</summary>

Remote desktop is part of every desktop build and links FFmpeg 9. You do not install FFmpeg
yourself: `bun scripts/fetch-ffmpeg.mjs` downloads the pinned LGPL FFmpeg 9 SDK (headers and
shared libraries, no GPL, nonfree, or OpenH264 code) for your machine from a prerelease of this
repository, checks its sha256 and build receipt, and places it in the gitignored
`src-tauri/resources/ffmpeg/sdk/`.

`.cargo/config.toml` points `FFMPEG_DIR` there, so `cargo build`, `cargo test`, and
`cargo tauri dev` link it, and dev binaries load it from there at run time. `cargo tauri dev`
and `cargo tauri build` run the fetch automatically; run it yourself before a plain `cargo`
command in a fresh clone. Prebuilt SDKs exist for three targets: `x86_64-unknown-linux-gnu`,
`universal-apple-darwin` (used on every Mac), and `x86_64-pc-windows-msvc`. On any other target, such as
Linux arm64, the fetch fails and you build FFmpeg 9 from source: run
`scripts/build-ffmpeg-lgpl.sh <new prefix> <new build dir>` (absolute paths) and set `FFMPEG_DIR` to the prefix
(`include/` and `lib/`). Set `FFMPEG_DIR` the same way to use your own FFmpeg 9 build.

</details>

<details>
<summary>The bot's agent</summary>

Ferryx ships and downloads no agent. The bot runs the one installed on your computer:
[mhc](https://github.com/Indosaram/mhc), or else `omo`, `senpi` or `pi`, found on your PATH. Install
it and sign in there, and update it on its own schedule. To use a specific program, set its path in
the bot's settings; `FERRYX_HUB_MHC_BIN` names an mhc outside your PATH.

</details>

### Run the site and docs

Astro + Starlight on port 14173 (`http://localhost:14173/`, `/docs/introduction/`, `/docs/shortcuts/`):

```bash
bun run --cwd site dev
```

### Validate changes

```bash
bun run --cwd ui build
bun run --cwd ui test
BASE_URL=/ bun run --cwd site build
cargo check --manifest-path src-tauri/Cargo.toml
```

## Repository layout

```text
ferryx/
├── src-tauri/   # Rust Tauri v2 core: PTY daemon, worktree leases, IPC, notifications, Axum relay gateway
├── ui/          # React frontend inside WebKit/WebView2: pane tiling, agent detection, shortcuts, search
├── site/        # Astro + Starlight landing page, docs, and embedded product demo (Cloudflare Workers)
└── docs/        # Specifications, audit logs, and reference material
```

## Contributing

Contributions are welcome. Branch from `main`, run the validation commands above, and open a pull
request describing the user-visible result. Contributions are accepted under the
[MIT License](LICENSE) (inbound = outbound); see [CONTRIBUTING.md](CONTRIBUTING.md).

Questions and ideas are welcome in [Discord](https://discord.gg/Z2hBkQEHUG).

## License

Open source under the [MIT License](LICENSE). See the [license FAQ](https://ferryx.dev/docs/license/) for common questions and historical release details.

- **Free for everyone:** the desktop app, headless CLI, mobile companion, and self-hosted relay (`ferryx-relay`) are MIT open source with no company-size cap or commercial-use restriction.
- **Trademarks & hosted service:** the MIT License covers source code and does not grant rights to the Ferryx name, logo, or official hosted service branding (`ferryx.dev` / `relay.ferryx.dev`); see [TRADEMARK.md](TRADEMARK.md). Optional paid plans cover the official hosted managed relay network and enterprise services ([Pricing & Plans](https://ferryx.dev/docs/pricing/)).
- **Earlier releases & contributions:** releases published before the MIT transition remain under the license they shipped with (Ferryx License 1.0 or SUL-1.0). Contributions follow standard MIT inbound = outbound; see [CONTRIBUTING.md](CONTRIBUTING.md) and [CLA.md](CLA.md).

## Code Signing Policy

- **Maintainer**: [@Indosaram](https://github.com/Indosaram)
- **Signing**: the macOS DMG is signed and notarized. On Windows, the Microsoft Store signs the package it publishes; the GitHub `.exe` installer and the Linux AppImage and `.deb` are not code-signed, so verify them against the release's `SHA256SUMS.txt`.
- **Privacy**: Ferryx stores workspace data locally. Remote access, embedded websites, external coding agents, and update services can exchange data over the network. See the [Ferryx Privacy Policy](https://ferryx.dev/privacy/) for data handling and deletion choices.
