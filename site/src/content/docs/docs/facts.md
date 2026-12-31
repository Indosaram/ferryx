---
title: Ferryx product facts
description: "Sourced Ferryx reference facts: MIT License, platform packages, shipped agent status manifests, managed worktree paths, and PTY daemon replay behaviour."
---

A single reference page of concrete, checkable facts about Ferryx. Every row names the file in
[the repository](https://github.com/Indosaram/ferryx) that backs it, so nothing here depends on
marketing copy. Figures that have not been measured are marked as such rather than estimated.

## What Ferryx is

Ferryx is a desktop terminal workspace for running several CLI coding agents at the same time.
Each agent runs in its own terminal pane and, when isolation is requested, its own managed Git
worktree. The desktop shell is Rust on Tauri v2, terminal output is parsed with `libghostty-vt`,
panes render through WGPU on a native child surface, and a headless Rust daemon owns the
pseudoterminals so sessions outlive the window.

## Identity and licensing

| Fact | Value | Source |
| :--- | :--- | :--- |
| Project name | Ferryx | `src-tauri/tauri.conf.json` (`productName`) |
| Bundle identifier | `com.ferryx.app` | `src-tauri/tauri.conf.json` |
| License | MIT License (OSI open source); trademarks governed separately by `TRADEMARK.md` | [`LICENSE`](https://github.com/Indosaram/ferryx/blob/main/LICENSE), [`TRADEMARK.md`](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md) |
| Current release | Calendar-versioned (`vYYYY.MM.DD.N`); see the latest published release and its notes | [Releases](https://github.com/Indosaram/ferryx/releases/latest) |
| Source repository | `github.com/Indosaram/ferryx` | GitHub |
| Price | Free and open source under MIT for any individual or organization; optional hosted managed relay plans ([pricing](/docs/pricing/)) | [Releases](https://github.com/Indosaram/ferryx/releases/latest) |

Ferryx is open source under the [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE)
(with a separate [`TRADEMARK.md`](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md) policy
covering the Ferryx name, logo, and hosted service branding). Use, modification, and redistribution
of the desktop app, CLI, mobile app, and self-hosted `ferryx-relay` are free for individuals and
companies of any size. Optional paid subscriptions apply only to the official managed relay service
(`relay.ferryx.dev`). Earlier releases published prior to the MIT transition remain under the license
they shipped with (Ferryx License 1.0 or SUL-1.0); see the [license FAQ](/docs/license/).

## Platforms and packages

| Platform | Package | Requirement |
| :--- | :--- | :--- |
| macOS | arm64 DMG (Apple Silicon), signed and notarised | macOS 10.15+ |
| Windows | [Microsoft Store](https://apps.microsoft.com/detail/9NLHQL5JNLM4) (`winget install --source msstore 9NLHQL5JNLM4`), signed with automatic updates; or `Ferryx_x64-setup.exe` direct installer (not code-signed) | Windows 10/11 x64 with WebView2 |
| Linux | AppImage (x86_64) | glibc 2.31+, WebKitGTK 4.0/4.1 with GTK 3 |
| Linux | Debian/Ubuntu `.deb` (x86_64) | glibc 2.31+, WebKitGTK 4.0/4.1 with GTK 3 |
| Linux headless | `ferryx-cli` single binary, PTY daemon and CLI (x86_64 and arm64) | No GUI or WebKit dependency |
| Mobile (iOS & Android) | Tauri v2 companion (`com.ferryx.mobile`), build from source; App Store & Google Play release pending | Connects to a Ferryx desktop/host over relay or direct QUIC (`mobile/README.md`) |

On Windows, the [Microsoft Store listing](https://apps.microsoft.com/detail/9NLHQL5JNLM4) (product ID `9NLHQL5JNLM4`, or `winget install --source msstore 9NLHQL5JNLM4`) is the signed channel and updates automatically through the Store. The `Ferryx_x64-setup.exe` in each GitHub release is the secondary direct installer (not code-signed, self-updating), while `Ferryx_x64.msix` is the unsigned Store-ingestion package rather than a sideloading installer.

For the Linux headless `ferryx-cli`, install with the one-line installer, which resolves the
current build rather than a pinned tag:

```bash
curl -fsSL https://relay.ferryx.dev/install.sh | bash
```

Local release assembly stages `ferryx-cli` beside the Linux AppImage and `.deb` (and, on macOS,
as an arm64 binary), so the installer has a current artifact to fetch; it falls back to the
GitHub release asset if the relay has no local copy. `cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --bin ferryx-cli`
remains available for building from source.

Every release publishes `SHA256SUMS.txt` beside the binaries, so a download can be checked with
`sha256sum -c SHA256SUMS.txt` before it is run.

## Coding agents

Agents are ordinary commands: anything you can start in a terminal runs in a Ferryx pane, including
Claude Code, Codex, and Antigravity (agy). What is agent-specific is *status detection* — reading a pane's
output to decide whether that agent is working, waiting on you, or idle.

Status-detection manifests ship for <!-- agents:count -->16<!-- /agents:count --> agents:
<!-- agents:list -->Aider, Antigravity, Claude Code, Cline, Codex, Crush, Cursor CLI, Droid, GitHub Copilot CLI, GJC, Grok, Kimi, OmO, omp, OpenCode, and pi<!-- /agents:list -->
(`crates/ferryx-agent-detect/src/manifests/`, registered in `crates/ferryx-agent-detect/src/engine.rs`; the list and count on this site are generated
from those manifests by `scripts/gen-site-agents.mjs`).
Detection drives the pane status indicator, notifications, and the macOS Dock attention badge.

## Git worktree isolation

| Fact | Value | Source |
| :--- | :--- | :--- |
| Managed worktree path | `.ferryx-worktrees/<workspace-id>/<slug>` inside the repository | `crates/ferryx-foundation/src/worktree_naming.rs` |
| Branch naming | `<prefix>/<workspace-id>/<slug>`; the prefix defaults to `ferryx` and is set per repository. A repository that already has `.orca-worktrees` (the older location, instead of `.ferryx-worktrees`) keeps the `orca` prefix and that directory unless you set a prefix | `crates/ferryx-foundation/src/worktree_naming.rs` |
| Path safety | Managed worktree paths are jailed to the repository root | `crates/ferryx-worktree/` |
| Worktree checkpoints | GC-safe anchored worktree checkpoints under `refs/ferryx/checkpoints/*` via a temporary index (backend + IPC implemented; UI wiring pending) | `crates/ferryx-worktree/src/checkpoint.rs`, `src-tauri/src/ipc/worktree_custody.rs` |
| Diff & Git client | No built-in diff viewer or Git commit/push UI on desktop (removed after v2026.1214.3) or mobile (removed 2026-12-29); read-only PR/CI badges and unified file previews remain | `crates/ferryx-remote-gateway/src/remote/server/git_routes.rs`, `crates/ferryx-file-preview/` |

The application manages worktree creation, naming, and removal using these conventions.

## Sessions and the daemon

| Fact | Value | Source |
| :--- | :--- | :--- |
| PTY owner | Headless Rust daemon, not the GUI process | `src-tauri/src/daemon/` |
| Transport | Unix domain socket on Unix; loopback TCP on Windows | `src-tauri/src/daemon/` |
| Output buffer | 512 KiB ring buffer per session with monotonic sequence numbers | `crates/ferryx-terminal/src/output_hub.rs` |
| Reconnect behaviour | Missed output is replayed; if the buffer wrapped, the client is told there is a gap instead of being shown a corrupted transcript | `crates/ferryx-terminal/src/output_hub.rs` |
| After a daemon or host restart | Processes do not survive. The conversation of a supported agent can be resumed in a new pane: <!-- agents:resumable -->`claude`, `codex`, `antigravity`, `opencode`, `pi`, `prime-agent`, `mimo-code`, `droid`, `grok`, `devin`, `omp`, `omo`, `kimi`, `gjc`, `copilot`, `cursor`, `cursor-agent`, `cline`, `crush`, and `maho`<!-- /agents:resumable --> | `ui/src/lib/agentResume.ts` (`RESUMABLE_TUI_AGENTS`) |

Closing or reloading the desktop window does not kill running agent processes while their daemon
remains alive. Stopping the daemon or rebooting its host can end live PTYs.

## Remote access

| Fact | Value | Source |
| :--- | :--- | :--- |
| Gateway | Authenticated Axum WebSocket server | `src-tauri/src/remote/` |
| Pairing | Account sign-in (email magic link); machines join with an enrollment code issued from the signed-in desktop | `src-tauri/src/remote/` |
| Mobile client | Tauri v2 iOS/Android companion (`com.ferryx.mobile`) with structured chat, interactive approval cards, custom DOM terminal grid (no xterm.js), native APNs/FCM + E2E Sealed Push, iOS Live Activities, CarPlay, Android Auto, and biometrics; standalone web remote client retired (2026-12-24); store publication pending | `mobile/`, `crates/ferryx-push/`, `ui/src/remote/` |
| Notifications & presence | Presence- and screen-capture-aware arbitration (`DesktopPresenceMap`, `CaptureGuard`), per-category push kinds & loudness, desktop-focus suppression, cross-device unread-mark clear, and macOS/Linux banner withdrawal | `crates/ferryx-notify/` |
| Off-LAN access | Configurable outbound relay tunnel; no inbound SSH port or public IP required | `src-tauri/src/remote/` |
| Paired machine path | Relay first; a live session upgrades to a direct QUIC path (UDP, IPv4) when both sides trust each other and RTT metrics warrant it, falling back to the relay on loss | `crates/ferryx-paired-host/`, `crates/ferryx-remote-direct/` |
| Relay encryption | Relay traffic is end-to-end encrypted with `Noise_IK_25519_ChaChaPoly_BLAKE2s`, and the relay refuses plaintext by default. Machines saved by an old PIN pairing have no attach key and must be added again with the account ([security](/docs/security/)) | `src-tauri/src/remote/attach_crypto.rs`, `src-tauri/src/remote/relay_server.rs` |
| Direct path | End-to-end encrypted between the two machines; the relay only carries the signed offer and answer. The account service is part of the trust root unless you pin keys manually ([security](/docs/security/#the-relay-host-is-part-of-the-trust-root)) | `src-tauri/src/paired_host/` |

A terminal exposed over a network is a shell on your machine. Keep remote access off unless you need
it, and prefer a trusted network path.

## Supervisor, vault, remote desktop, and cloud hosts

| Fact | Value | Source |
| :--- | :--- | :--- |
| Supervisor channels | Optional owner chat and autonomous oversight across Slack, Discord, Telegram (long polling, no public webhook), in-app chat, and voice (incl. CarPlay / Android Auto) | `crates/ferryx-hub-chat/`, `crates/ferryx-hub-voice/`, `crates/ferryx-hub-runtime/` |
| Supervisor agent host | Cross-platform hidden daemon PTY panes (`PaneHost`) with one-shot structured judgment runs and platform-native command guards across macOS, Linux, and Windows | `crates/ferryx-hub-supervisor/src/supervisor/` |
| Agent Vault | Daemon-hosted `keyferryx` secret broker (`ferryx-cli vault`, `ferryx-vault` MCP) with zero-read secret injection, 1Password/Bitwarden backends, headless browser login fill, and Touch ID / Windows Hello / polkit / phone biometric approval | `crates/ferryx-vault/`, `docs/vault/AGENT_VAULT.md` |
| Remote desktop & computer use | Cross-platform P2P desktop streaming (`ferryx-rd`, FFmpeg 9) plus agent GUI automation (`ferryx-cli rd`, `ferryx-rd` MCP) with exclusive single-driver leases and human handoff on local and paired hosts | `crates/ferryx-rd/`, `src-tauri/resources/agent-skills/ferryx-computer-use/SKILL.md` |
| Multi-account quota routing | Named Claude/Codex account homes with bounded 5h/7d quota probes and owner-listed automatic fallback routing | `crates/ferryx-agent-accounts/` |
| Cloud hosts | `ferryx-cli cloud` provisions disposable Linux sandboxes across 6 providers (`daytona`, `freestyle`, `codespaces`, `instabox`, `e2b`, `blaxel`) with a zero-secret-on-box HTTP credential proxy | `crates/ferryx-cloud-host/`, `docs/cloud-hosts.md` |

## Rendering and architecture

| Layer | Implementation | Source |
| :--- | :--- | :--- |
| Terminal parser | `libghostty-vt` via FFI | `crates/ferryx-native-vt/src/sys/ffi.rs` |
| Desktop renderer | WGPU native child surfaces (Metal, Vulkan, DX12) | `crates/ferryx-native-terminal/src/renderer/` |
| Application shell | Tauri v2 with the OS webview for desktop UI chrome; no Electron | `src-tauri/tauri.conf.json` |
| Embedded browser | On-demand provisioned Chromium (CEF) browser tabs beside terminal panes, with managed profiles, extensions, Maho browser chat, and `ferryx-browser` MCP/CLI agent control | `crates/ferryx-browser-engine/`, `crates/ferryx-browser-host/`, `ui/src/components/browser/` |
| UI | React 18 with a hook-based workspace store and binary pane split trees | `ui/src/state/` |

## What is not claimed

No comparative performance numbers against Electron applications, other terminals, or other agent
workspaces are published here, because none have been measured under a shared methodology. The only
figure the project publishes is an internal offscreen WGPU render benchmark (50-frame p50 of 3.10 ms
on an Apple M4 Max), which measures Ferryx's own render path and nothing else.

## Where to go next

- [Introduction](/docs/introduction/) — install and first session.
- [Technical architecture](/docs/architecture/) — how the daemon, replay protocol, and renderer fit together.
- [Running coding agents in parallel](/use-cases/parallel-ai-agents/) — the workflow these facts serve.
- [Comparisons](/compare/) — architecture and licensing comparisons with other tools.
