---
title: "Ferryx vs MonoCode: Relay-Backed Workspace or Direct P2P Agent GUI"
description: "MonoCode is an MIT-licensed coding-agent GUI moving to a Rust and GPUI v2 rewrite with direct P2P QUIC. Compare it with Ferryx on terminals and workflows."
draft: false
---

[MonoCode](https://github.com/hardbeat920/monocode) is an MIT-licensed GUI for running coding agents side by side, notable for a direct mutual-auth QUIC mobile link that uses no vendor relay and per-turn git checkpoints (`undo_turn`). Active feature work has moved from the v1 Tauri app to **MonoCode v2**, a ground-up native Rust and GPUI rebuild ([README](https://github.com/hardbeat920/monocode)). [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace in Rust on Tauri v2 with a persistent PTY daemon, managed worktrees, and an expanded security and remote-desktop stack.

Facts as of 2027-01-02: checked on 2027-01-02 against the MonoCode [README](https://github.com/hardbeat920/monocode), [LICENSE](https://github.com/hardbeat920/monocode/blob/main/LICENSE), and releases [v0.16.0](https://github.com/hardbeat920/monocode/releases/tag/v0.16.0) / [native-v0.16.0-preview.14](https://github.com/hardbeat920/monocode/releases). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | MonoCode |
| :--- | :--- | :--- |
| Platforms & status | macOS arm64, Windows x64, Linux x64, headless `ferryx-cli`, Tauri mobile (store pending); continuous calendar releases | v1 Tauri 2 desktop (`v0.16.0`) plus experimental Rust + GPUI native preview (`preview.14`); active feature work shifted to MonoCode v2 ([README](https://github.com/hardbeat920/monocode)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal | v1 Tauri + xterm.js 6; native/v2 Rust + GPUI with `alacritty_terminal` ([releases](https://github.com/hardbeat920/monocode/releases)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501); hidden-pane `PaneHost` supervisor across macOS, Linux, and Windows | Structured protocols for Claude Code, Codex, Cursor, Grok Build, OpenCode, Antigravity, Pi, omp, fx, Hermes Agent and Devin ([README](https://github.com/hardbeat920/monocode)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | Sibling `<repo>-worktrees` checkouts and remote SSH machines in v2 ([README](https://github.com/hardbeat920/monocode)) |
| Checkpoints & review | Worktree checkpoint backend (`refs/ferryx/checkpoints/*`, UI pending); no built-in diff viewer or Git write UI | Git checkpoints under `refs/monocode/checkpoints/` with `undo_turn`, turn recordings, tool diff previews and `gh pr create` ([repo](https://github.com/hardbeat920/monocode)) |
| Remote & mobile | End-to-end encrypted relay (self-hostable) + opportunistic P2P QUIC; native APNs/FCM + Sealed Push (store pending) | Direct mutual-auth QUIC on port 38416 with UPnP/NAT-PMP and no vendor relay; Expo mobile and push ([repo](https://github.com/hardbeat920/monocode)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | MIT ([LICENSE](https://github.com/hardbeat920/monocode/blob/main/LICENSE)) |

## Where the two actually differ

**Relay-plus-P2P vs. P2P-only.** MonoCode avoids any hosted relay by connecting the phone directly to the desktop over mutual-auth QUIC, which works well when port forwarding or UPnP succeeds. Ferryx keeps an outbound end-to-end encrypted relay as the baseline so machines behind strict NAT or corporate firewalls still connect, then upgrades live sessions to direct QUIC opportunistically.

**Per-turn rollback vs. workspace breadth.** MonoCode already exposes `undo_turn` over hidden git refs alongside tool diff previews and PR creation. Ferryx has GC-safe `refs/ferryx/checkpoints/*` in its Rust backend without UI wiring yet, and invests more heavily in daemon upgrade handovers, zero-read Agent Vault (`ferryx-vault`), embedded Chromium (CEF) browser control, cross-platform agent computer use (`ferryx-rd`), and multi-channel supervisor automation.

**Transition state.** MonoCode's v1 repository is effectively stable while active work shifts to its v2 Rust/GPUI rewrite (long-running coworker threads, interactive Canvas prototypes, voice). Ferryx ships continuously on one active tree.

## What MonoCode does better

MonoCode's zero-relay direct QUIC design, working `undo_turn` per-turn checkpoints, planned v2 pure-native GPUI stack with interactive Canvas prototypes, and MIT license are compelling if you want a clean structured GUI without a relay server.

## When MonoCode is the better choice

Choose MonoCode if you want an agent GUI with working per-turn rollback, no relay dependency, and are excited about its Rust/GPUI v2 coworker direction. Choose Ferryx if you need reliable off-LAN traversal behind strict NAT, native `libghostty-vt`/WGPU terminals today, daemon-to-daemon upgrade survival, or integrated Vault, CEF browser, and remote desktop surfaces.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
