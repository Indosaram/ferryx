---
title: "Ferryx vs Tern: Two Rust Terminal Workspaces for Agents"
description: Tern launched as an MIT open-source Rust terminal workspace with native blocks, Luau plugins and reboot restore. Compare it with Ferryx.
draft: false
---

[Tern](https://github.com/stencil-hq/tern) is a Rust-native terminal workspace from Stencil that graduated from closed beta to **MIT open source (1.0)** on 2026-12-20. Its desktop window has no bundled Chromium and draws native blocks (git, files, notebooks, kanban, Mermaid, math, and web) through its Tern Surface Protocol, extended by Luau plugins. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace in Rust on Tauri v2 with `libghostty-vt`/WGPU terminals, managed git worktrees, and an agent security and remote-desktop stack.

Facts as of 2027-01-02: checked on 2027-01-02 against the [Tern repository](https://github.com/stencil-hq/tern), release [v1.0.8](https://github.com/stencil-hq/tern/releases/tag/v1.0.8) (2026-12-31), the [Tern site](https://stencil.so/tern), and the [Tern docs](https://docs.stencil.so/tern/concepts/architecture.html). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Tern |
| :--- | :--- | :--- |
| Availability | Public calendar-versioned releases on GitHub and Microsoft Store | Public MIT 1.0 releases on GitHub (`v1.0.8`) and `build.stencil.so/tern` ([repo](https://github.com/stencil-hq/tern), [v1.0.8](https://github.com/stencil-hq/tern/releases/tag/v1.0.8)) |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli`, Tauri mobile (store pending) | macOS, Windows and Linux desktop, plus iOS beta and web tab ([repo](https://github.com/stencil-hq/tern), [v1.0.8](https://github.com/stencil-hq/tern/releases/tag/v1.0.8)) |
| Shell & blocks | Tauri v2 UI shell; `libghostty-vt` FFI + WGPU terminals; on-demand Chromium (CEF) browser tabs | Pure Rust native workspace with no bundled Chromium; native blocks & Tern Surface Protocol ([stencil.so/tern](https://stencil.so/tern)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501, 20 resumable); hidden-pane `PaneHost` supervisor | Native `omp` integration drawn over the Surface Protocol ([stencil.so/tern](https://stencil.so/tern)); built-in detection for other CLI agents is not stated by the project |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([stencil.so/tern](https://stencil.so/tern)) |
| After a reboot | Closing the window keeps sessions; daemon handover keeps PTYs across upgrades; after a reboot Ferryx reopens interrupted shells and resumes supported agent conversations without prior visual scrollback | Restores panes in their directory over their prior scrollback, with `omp` mid-conversation ([stencil.so/tern](https://stencil.so/tern)) |
| Remote & port forwarding | E2E encrypted Noise IK relay + P2P QUIC + saved SSH tunnels; Tauri mobile with native push (store pending) | `tern remote serve` over QUIC with post-quantum encryption (`v1.0.8`), Tailscale support, and click-to-forward remote `localhost` links in your browser ([v1.0.8](https://github.com/stencil-hq/tern/releases/tag/v1.0.8)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | MIT ([repo](https://github.com/stencil-hq/tern)) |

## Where the two actually differ

**Native blocks & plugins vs. agent operations stack.** Tern treats the terminal as one native block among many — files, line-staging git, SQLite, Jupyter notebooks, kanban, Mermaid diagrams, and Luau plugins with host and window halves ([architecture](https://docs.stencil.so/tern/concepts/architecture.html)). Ferryx focuses on multi-agent operations: root-jailed worktree isolation per agent, status detection across 16 CLIs, a zero-read Agent Vault (`ferryx-vault`), cross-platform P2P remote desktop and computer use (`ferryx-rd`), an agent-drivable Chromium browser (`ferryx-browser` MCP), disposable cloud sandboxes (`ferryx-cli cloud`), and a Slack/Discord/Telegram supervisor.

**Reboot restore and port forwarding.** Tern restores scrollback visually after a reboot and forwards clicked remote `localhost` links straight into your local browser (`v1.0.8`). Ferryx preserves live PTYs across daemon upgrades via handover and automatically reopens shells / resumes 20 CLI agents after a reboot, but does not yet restore prior visual scrollback or one-click desktop `localhost` forwarding.

**Licensing.** With Tern's December 2026 MIT 1.0 launch and Ferryx's transition to MIT, both projects are now MIT-licensed open source and installable today.

## What Tern does better

Tern's pure-native zero-Chromium UI, Surface Protocol for rich native rendering, Luau plugin SDK, post-quantum QUIC remote transport, click-to-forward remote `localhost` links, reboot scrollback preservation, and built-in git/notebook/file blocks make it a standout MIT-licensed workspace for power users.

## When Tern is the better choice

Pick Tern if you want a pure-native, plugin-extensible workspace that replaces git clients, notebooks, and boards beside your shell. Pick Ferryx when you run multiple CLI agents (Claude Code, Codex, Cursor, OpenCode, etc.) in isolated git worktrees and want cross-agent status detection, a zero-read Agent Vault, cross-platform agent computer use, or a multi-channel autonomous supervisor.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
