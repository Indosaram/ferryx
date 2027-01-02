---
title: "Ferryx vs T3 Code: Terminal Workspace or Agent Control Plane"
description: T3 Code is an MIT control plane for coding agents with desktop, web and phone apps. Compare it with Ferryx on terminals, worktrees and remote access.
draft: false
---

[T3 Code](https://github.com/pingdotgg/t3code) is the open-source control plane for coding agents from T3 Tools: it runs agents on your machine through structured provider protocols, gives them one chat interface with per-turn git checkpoints, and lets you review diffs and approve steps from your phone or browser. The source is MIT-licensed, with a separate trademark policy. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace where each agent runs in its own native GPU terminal pane, optionally in a managed git worktree.

Facts as of 2027-01-02: checked on 2027-01-02 against the T3 Code [README](https://github.com/pingdotgg/t3code), its [source control](https://github.com/pingdotgg/t3code/blob/main/docs/user/source-control.md) and [remote access](https://github.com/pingdotgg/t3code/blob/main/docs/user/remote-access.md) docs, stable release [v0.1.18](https://github.com/pingdotgg/t3code/releases/tag/v0.1.18) (2026-12-26), and early-January `v0.1.19-nightly` builds ([releases](https://github.com/pingdotgg/t3code/releases)). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | T3 Code |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli`, Tauri mobile (store pending) | macOS, Windows and Linux desktop; `t3` CLI; web app; published iOS and Android apps ([README](https://github.com/pingdotgg/t3code)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal; on-demand Chromium (CEF) browser tabs | Electron desktop app with `node-pty` and `libghostty-vt` in WebAssembly ([README](https://github.com/pingdotgg/t3code)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501); hidden-pane `PaneHost` supervisor across macOS, Linux, and Windows | Claude Code, Codex, native GitHub Copilot, OpenCode, Grok Build, Antigravity, Kiro, Pi, Muse Code, fx and ACP agents; parallel subagents & on-demand MCP ([README](https://github.com/pingdotgg/t3code), [v0.1.18](https://github.com/pingdotgg/t3code/releases/tag/v0.1.18)) |
| Worktrees & checkpoints | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to repo root; checkpoint backend (`refs/ferryx/checkpoints/*`, UI pending) | Per-thread git worktrees plus per-turn hidden git checkpoints (`refs/t3/checkpoints/`) with restore ([source control](https://github.com/pingdotgg/t3code/blob/main/docs/user/source-control.md)) |
| Git & PR flow | No built-in diff viewer or Git commit/push UI on desktop or phone (removed Dec 2026); read-only PR/CI badges and unified file previews | Full review-to-PR flow (`@pierre/diffs`), multi-forge PR creation, and watched PR auto-wake ([source control](https://github.com/pingdotgg/t3code/blob/main/docs/user/source-control.md), [releases](https://github.com/pingdotgg/t3code/releases)) |
| Remote & mobile | End-to-end encrypted Noise IK relay (self-hostable) + P2P QUIC; Tauri mobile with native APNs/FCM + Sealed Push + Live Activities (store pending) | LAN, Tailscale or account-based T3 Connect relay with APNs push and published mobile/web apps ([remote access](https://github.com/pingdotgg/t3code/blob/main/docs/user/remote-access.md)); end-to-end encryption on T3 Connect is not stated by the project |
| License & telemetry | MIT License (OSI open source; trademarks in `TRADEMARK.md`); zero third-party telemetry | MIT for source code (trademarks excluded); PostHog telemetry on by default with env opt-out ([README](https://github.com/pingdotgg/t3code)) |

## Where the two actually differ

**Threads or terminals.** T3 Code turns each agent into a structured chat thread: you can switch models mid-thread, run parallel subagents, hand groups of threads across linked machines, and auto-resume when a usage limit resets. Ferryx keeps user panes on each agent's own real terminal UI rendered with native `libghostty-vt` and WGPU (with a Chat View overlay and OSC 7501 status), while running autonomous supervisor workflows in hidden daemon panes (`PaneHost`).

**Git workflow and checkpoints.** T3 Code carries a thread from per-turn git checkpoints through diff review to commit, push, and pull request across multiple forges. Ferryx removed its desktop diff/Git write controls (December 15) and phone Git client (December 29) so diffs and commits stay in your editor or CLI; its GC-safe `refs/ferryx/checkpoints/*` backend is implemented in Rust without UI wiring yet.

**Remote, security, and surrounding surfaces.** T3 Code ships published iOS, Android, and web clients out of the box. Ferryx's mobile companion has native APNs/FCM Sealed Push, Live Activities, and CarPlay in source but is not yet published on app stores (and retired its web client on December 24). Around the terminal, Ferryx adds an end-to-end encrypted self-hostable relay + P2P QUIC, zero telemetry, a zero-read Agent Vault (`ferryx-vault`), embedded Chromium (CEF) browser control, and cross-platform remote desktop/computer use (`ferryx-rd`).

## What T3 Code does better

T3 Code ships published iOS and Android apps, a web client, per-turn git checkpoint restore in the UI, one-button multi-forge pull requests with diff review, watched-PR auto-wake, usage-limit auto-resume, parallel subagent threads, backed by a large community (both tools are MIT-licensed).

## When T3 Code is the better choice

Choose T3 Code if you want agents as structured chat threads with per-turn rollback, built-in diff review to PR merge, and ready-to-install phone and web apps . Choose Ferryx when you want each agent's real GPU-rendered terminal UI, daemon-to-daemon upgrade handovers, zero telemetry, an end-to-end encrypted self-hostable relay, a zero-read Agent Vault, or cross-platform remote desktop and computer use.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
