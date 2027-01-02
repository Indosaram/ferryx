---
title: "Ferryx vs Paseo: Terminal Workspace or Multi-Device Agent Hub"
description: "Paseo is an Apache-2.0 agent workspace across desktop, mobile and web with an experimental GPUI app. Compare it with Ferryx on terminals, rewind and remote."
draft: false
---

[Paseo](https://github.com/getpaseo/paseo) is an Apache-2.0 coding-agent workspace that drives Claude Code, Codex, Copilot, OpenCode, and other agents through a Node daemon reachable from Electron, an experimental native GPUI desktop app, a browser, and mobile apps. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace in Rust on Tauri v2 where each agent runs in its own GPU-rendered terminal pane and managed git worktree.

Facts as of 2027-01-02: checked on 2027-01-02 against the Paseo [README](https://github.com/getpaseo/paseo), [LICENSE](https://github.com/getpaseo/paseo/blob/main/LICENSE), and releases [v0.23.3](https://github.com/getpaseo/paseo/releases/tag/v0.23.3) / [v0.23.4-nightly](https://github.com/getpaseo/paseo/releases). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Paseo |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli`, Tauri mobile (store pending) | Desktop installers (Electron plus experimental Rust/GPUI native preview for macOS 15+ Apple Silicon and Linux x64), web client, iOS TestFlight and Android APK ([releases](https://github.com/getpaseo/paseo/releases)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal; custom DOM grid on mobile | Electron desktop (and experimental GPUI native preview), `node-pty` + xterm.js 6 WebGL on desktop, native grid renderer on mobile ([repo](https://github.com/getpaseo/paseo)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501); hidden-pane `PaneHost` supervisor across macOS, Linux, and Windows | Claude Code SDK, Codex `app-server`, ACP, OpenCode, Mistral Vibe and subagent tracking ([repo](https://github.com/getpaseo/paseo)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | Metadata-tagged git worktrees created under `~/.paseo` ([repo](https://github.com/getpaseo/paseo)) |
| Review & rewind | No built-in diff viewer or Git write UI; read-only PR/CI badges; worktree checkpoint backend (`refs/ferryx/checkpoints/*`, UI pending) | Live `checkout_diff_update`, multi-forge pull request creation, and per-message rewind of conversation, files, or both ([repo](https://github.com/getpaseo/paseo)) |
| Remote & push | End-to-end encrypted Noise IK relay (self-hostable) + P2P QUIC; native APNs/FCM + Sealed Push + Live Activities (mobile store release pending) | End-to-end encrypted Noise NK relay (`relay.paseo.sh`), Expo push with presence-aware suppression, TestFlight iOS and Android APK ([releases](https://github.com/getpaseo/paseo/releases)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | Apache-2.0 ([LICENSE](https://github.com/getpaseo/paseo/blob/main/LICENSE)) |

## Where the two actually differ

**Structured threads vs. native PTY panes.** Paseo drives agents through structured provider SDKs and ACP, which makes per-message conversation/file rewind, chat forking, and diff streaming native parts of the UI. Ferryx keeps user panes on real PTYs rendered with `libghostty-vt` and WGPU so any CLI tool works unmodified, while running autonomous supervisor tasks in hidden daemon panes (`PaneHost`) across macOS, Linux, and Windows.

**Mobile availability today.** Paseo already distributes iOS builds via TestFlight, Android APKs on GitHub releases, and a web client, with a native mobile terminal grid renderer. Ferryx's Tauri mobile companion implements native APNs/FCM push, Sealed Push, Live Activities, and CarPlay/Android Auto in source, but its store listings are still pending and its standalone web client was retired in December 2026.

**Beyond the terminal.** Ferryx bundles on-demand Chromium (CEF) browser tabs with `ferryx-browser` MCP control, a zero-read Agent Vault (`ferryx-vault`), cross-platform P2P remote desktop and agent computer use (`ferryx-rd`), and disposable cloud sandboxes (`ferryx-cli cloud`). Paseo stays focused on multi-device agent orchestration, diffs, and rewind.

## What Paseo does better

Paseo's three-mode per-message rewind (conversation, files, or both), live checkout diffs, multi-forge PR creation, ready-to-install TestFlight/APK/web clients, and Apache-2.0 license (including an explicit patent grant) are clear advantages if you want a structured multi-device workflow without building mobile binaries from source.

## When Paseo is the better choice

Choose Paseo if you want an Apache-2.0, install-today phone and web companion with structured agent chats, live diffs, and one-click per-message file rollback. Choose Ferryx if you want native `libghostty-vt`/WGPU terminals, daemon-to-daemon upgrade handovers, a zero-read secret vault, an agent-drivable Chromium browser, or cross-platform remote desktop and computer use.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
