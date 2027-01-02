---
title: "Ferryx vs GOAT 2: Terminal Workspace or Bot-First Agent Environment"
description: GOAT 2 is a bot-first agent development environment with a Rust host, a thin Electron shell and an encrypted machine mesh. Compare it with Ferryx.
draft: false
---

[GOAT 2](https://github.com/goat-si/goat) is an MIT-licensed, bot-first agent development environment (ADE): long-lived bots sit in the foreground with delegated worker threads beneath them, driven by a standalone Rust host and linked across machines by the encrypted Pen 2 mesh. Having graduated from nightly-only previews to `v0.1.6` stable tags (plus a native Android beta), it approaches orchestration from threads rather than terminal panes. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace where each agent runs in a real GPU-rendered terminal pane, optionally in its own managed git worktree.

Facts as of 2027-01-02: checked on 2027-01-02 against the GOAT 2 [README](https://github.com/goat-si/goat), the [Pen 2 guide](https://github.com/goat-si/goat/blob/goat2/pen/README.md), and release [goat2-v0.1.6](https://github.com/goat-si/goat/releases/tag/goat2-v0.1.6) (2027-01-02) plus the [goat2-releases](https://github.com/goat-si/goat2-releases/releases) feed. Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | GOAT 2 |
| :--- | :--- | :--- |
| Release channel | Calendar-versioned releases (`v2026.1229.1`) | `v0.1.6` stable and nightly releases plus native Android beta ([releases](https://github.com/goat-si/goat/releases/tag/goat2-v0.1.6), [goat2-releases](https://github.com/goat-si/goat2-releases/releases)) |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli` | macOS Apple Silicon, Linux x64 and arm64, Windows x64 and arm64; headless host installer ([README](https://github.com/goat-si/goat), [v0.1.6](https://github.com/goat-si/goat/releases/tag/goat2-v0.1.6)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal | Thin Electron window over a React UI with standalone Rust `goat2-host` ([README](https://github.com/goat-si/goat)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501) + hidden-pane `PaneHost` supervisor | Codex, Claude Code, ACP agents, Cursor, OpenCode, Muse, Pi and OmO driven through structured CLIs and protocols ([README](https://github.com/goat-si/goat)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([README](https://github.com/goat-si/goat)) |
| Control & channels | `ferryx-cli mcp`, `ferryx-rd` cross-platform computer use, CEF `ferryx-browser` MCP, `ferryx-vault`, Slack/Discord/Telegram/Voice supervisor | Progressive MCP control plane, Computer Use, sandboxed browser helper, synced Markdown memory, Slack and pluggable channels ([README](https://github.com/goat-si/goat)) |
| Remote & mobile | E2E encrypted Noise IK relay + P2P QUIC; Tauri mobile with native APNs/FCM + Sealed Push + Live Activities (store pending) | Pen 2 end-to-end encrypted peer mesh with OpenRaft coordination and native/Expo mobile apps ([Pen 2](https://github.com/goat-si/goat/blob/goat2/pen/README.md), [goat2-releases](https://github.com/goat-si/goat2-releases/releases)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | MIT ([README](https://github.com/goat-si/goat)) |

## Where the two actually differ

**Bot threads vs. terminal panes.** GOAT 2 drives every agent through structured interfaces (`app-server`, `stream-json`, ACP) and presents work as foreground bots with delegated worker threads, synced Markdown memory, and runtime stamps. Ferryx keeps user sessions in real GPU-rendered terminals with managed worktrees while running its own autonomous supervisor hub (`PaneHost`) across Slack, Discord, Telegram, app chat, and voice.

**Fleet coordination vs. terminal/vault stack.** GOAT 2 uses OpenRaft over its Pen 2 peer mesh to place work across laptops and headless servers, and ships Windows/Linux arm64 desktop builds. Ferryx pairs machines over Noise IK relays with direct QUIC upgrades and differentiates on its native `libghostty-vt`/WGPU terminal, zero-read Agent Vault (`ferryx-vault`), daemon upgrade handovers, and CarPlay/Live Activities mobile bridge.

## What GOAT 2 does better

GOAT 2's bot-and-thread model with synced Markdown memory, OpenRaft multi-machine fleet placement, native Windows/Linux arm64 desktop builds, stand out if you prefer a thread-first ADE over a terminal workspace (both are MIT-licensed).

## When GOAT 2 is the better choice

Choose GOAT 2 if you think in bots and delegated threads rather than terminals, want OpenRaft coordination across a fleet of your own machines, . Choose Ferryx when you want each agent's real GPU-rendered terminal UI, root-jailed managed worktrees, a zero-read Agent Vault, and daemon-to-daemon upgrade survival.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
