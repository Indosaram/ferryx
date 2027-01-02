---
title: "Ferryx vs Zeron: Two Native Control Planes for Coding Agents"
description: Zeron is an MIT-licensed native Rust control plane for coding agents with optional multi-device sync. Compare it with Ferryx on architecture and worktrees.
draft: false
---

[Zeron](https://github.com/zeronsh/zeron) is an MIT-licensed native control plane for Claude Code, Codex, Cursor, Devin, and other coding agents. Its desktop app is built on `zgx` — native Rust with a hot-reloading Luau UI and embedded Ghostty — runs locally by default with no account required, and adds multi-device sync when you sign in. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace in Rust on Tauri v2 where each agent runs in a native `libghostty-vt`/WGPU terminal pane, optionally in a managed git worktree.

Facts as of 2027-01-02: checked on 2027-01-02 against the Zeron [README](https://github.com/zeronsh/zeron), its [ARCHITECTURE.md](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md), and release [v0.3.41](https://github.com/zeronsh/zeron/releases/tag/v0.3.41) (2027-01-02). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Zeron |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli`, Tauri mobile (store pending) | macOS Apple Silicon (13+), Windows x64, Linux x64/arm64; headless Linux VPS daemon; published iOS App Store and Android apps ([README](https://github.com/zeronsh/zeron), [v0.3.41](https://github.com/zeronsh/zeron/releases/tag/v0.3.41)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal; on-demand Chromium (CEF) for browser tabs | `zgx`: pure native Rust host with hot-reloading Luau UI and embedded Ghostty; no webview or Chromium ([README](https://github.com/zeronsh/zeron)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501); hidden-pane `PaneHost` supervisor across macOS, Linux, and Windows | Structured protocols for Claude Code, Codex, Cursor, OpenCode, Devin, Grok, Hermes, Pi, Oh My Pi, Antigravity, Muse Code and fx ([README](https://github.com/zeronsh/zeron)) |
| Worktrees & review | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to repo root; no diff viewer or Git write UI | Engine-owned repos and worktrees (`~/.zeron/worktrees`) with unified diff, turn snapshots, and `gh` PR inspection ([architecture](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md)) |
| After a restart | Closing the window keeps sessions; daemon handover keeps PTYs across upgrades; after crash/reboot, Ferryx reopens interrupted shells and resumes supported agents | Headless installer runs the engine as a service surviving reboots; whether running agent processes resume automatically is not stated by the project ([README](https://github.com/zeronsh/zeron)) |
| Remote & mobile | End-to-end encrypted Noise IK relay (self-hostable) + P2P QUIC; Tauri mobile with native APNs/FCM + Sealed Push + Live Activities (store pending) | Optional sign-in syncs Loro CRDT sessions via Cloudflare Durable Objects with edge APNs push and published native mobile apps ([architecture](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md)); end-to-end encryption of synced data is not stated by the project |
| License & telemetry | MIT License (OSI open source; trademarks in `TRADEMARK.md`); zero third-party telemetry | MIT; no third-party product analytics found ([README](https://github.com/zeronsh/zeron)) |

## Where the two actually differ

**Native Rust/Luau UI vs. Tauri + expanded platform.** Zeron replaces webviews completely with its own Rust/Luau `zgx` UI, yielding a pure-native experience with hot-reloading plugins, themes, and templates. Ferryx uses Tauri v2 for desktop chrome while rendering terminals natively through `libghostty-vt` and WGPU, and expands around the terminal with on-demand Chromium (CEF) browser tabs (`ferryx-browser` MCP), a zero-read Agent Vault (`ferryx-vault`), cross-platform P2P remote desktop and agent computer use (`ferryx-rd`), and a multi-channel supervisor hub.

**Sync model.** Zeron works offline with no account until you sign in; signed-in devices sync sessions as Loro CRDT documents through Cloudflare Durable Objects. Ferryx pairs machines through an account and relays Noise IK end-to-end encrypted traffic (with a self-hostable `ferryx-relay` binary) that upgrades opportunistically to direct P2P QUIC.

**Mobile.** Zeron already publishes native iOS App Store and Android apps on a shared Rust core. Ferryx's Tauri v2 mobile companion ships native APNs/FCM Sealed Push, iOS Live Activities, and CarPlay/Android Auto in source, but its store publication is still pending.

## What Zeron does better

Zeron's pure-native `zgx` shell with zero webview/Chromium, hot-reloading Luau plugins/themes/templates, built-in diff pane and turn snapshots, published iOS and Android apps, zero-account local default, make it one of the strongest native peers in this category (both tools are MIT-licensed).

## When Zeron is the better choice

Choose Zeron if you want a pure-native control plane with published mobile apps, Luau extensibility, CRDT multi-device sync, and built-in diff review. Choose Ferryx when you want each agent's own real terminal UI with daemon-to-daemon upgrade handovers, a self-hostable end-to-end encrypted relay with direct QUIC, a zero-read Agent Vault, an agent-drivable Chromium browser, or cross-platform remote desktop and computer use.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
