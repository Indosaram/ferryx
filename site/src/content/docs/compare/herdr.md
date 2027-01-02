---
title: "Ferryx vs Herdr: Desktop Workspace or Terminal Multiplexer"
description: Herdr is a Rust TUI multiplexer for coding agents that runs inside your terminal. Compare it with Ferryx on architecture, sessions, remote work and status.
draft: false
---

[Herdr](https://github.com/herdrdev/herdr) calls itself "the runtime your coding agents live on": a single Rust binary (`herdr-core`) that runs inside whatever terminal you already use, keeps agent terminals in a background server, and marks every pane as working, blocked, or idle. It also serves as the underlying runtime for companion apps such as Ovis and Doriterm. [Ferryx](https://github.com/Indosaram/ferryx) is a desktop terminal workspace written in Rust on Tauri v2 that also keeps agents in a background daemon. The real split is the interface layer: Herdr is a tmux-style TUI inside your terminal; Ferryx is its own desktop workspace.

Facts as of 2027-01-02: checked on 2027-01-02 against the Herdr [README](https://github.com/herdrdev/herdr#readme), latest stable release [v0.9.5](https://github.com/herdrdev/herdr/releases/tag/v0.9.5) and December 2026 preview builds ([releases](https://github.com/herdrdev/herdr/releases)), its [documentation](https://herdr.dev/docs/), and the linked issues; Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page.

## Availability at a glance

| | Ferryx | Herdr |
| :--- | :--- | :--- |
| Form | Desktop app (Tauri v2) with WGPU terminals, plus headless `ferryx-cli` | TUI multiplexer, one Rust binary, runs inside your terminal ([README](https://github.com/herdrdev/herdr#readme)) |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli` (x86_64/arm64) | Linux and macOS via install script, Homebrew or mise; Windows via PowerShell installer ([README](https://github.com/herdrdev/herdr#readme)) |
| Agents | Any CLI agent; status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501, `ferryx-cli agents` & MCP | Any CLI agent, with working/blocked/idle status and socket orchestration API ([docs](https://herdr.dev/docs/agent-skill/)) |
| Remote | Paired hosts over E2E encrypted relay + P2P QUIC, SSH workspaces & tunnels, Tauri mobile app (store pending) | Saved SSH machines in one TUI window with independent reconnects ([README](https://github.com/herdrdev/herdr#readme)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | Apache-2.0 (relicensed from AGPL-3.0 in July 2026, [#1340](https://github.com/herdrdev/herdr/issues/1340)) |

## Where the two actually differ

**Interface layer.** Herdr needs no window manager or desktop environment: it runs over plain SSH, on a headless server, or inside your preferred terminal with tmux-style prefix keys. Ferryx is a desktop workspace with its own WGPU terminal surface, on-demand Chromium (CEF) browser tabs, `ferryx-vault`, `ferryx-rd` remote desktop, and a mobile companion. Because Herdr nests inside another terminal, it faces outer-terminal layering limits (such as [60 Hz frame cap #1134](https://github.com/herdrdev/herdr/issues/1134) and [colored underline differences #1178](https://github.com/herdrdev/herdr/issues/1178)), whereas Ferryx draws directly to a WGPU child surface at display rate.

**What survives what.** Both keep agents alive when the client disconnects, and both document that a daemon or host reboot ends live processes ([Herdr session state](https://herdr.dev/docs/session-state/)). Both restore layouts and resume supported agents afterward; Ferryx also performs daemon-to-daemon upgrade handovers so PTYs stay alive across software updates.

**Worktrees.** Both manage git worktrees per agent. Ferryx jails managed paths inside the repository at `.ferryx-worktrees/<workspace-id>/<slug>` on `ferryx/<workspace-id>/<slug>`. Herdr places checkouts under a configurable directory (`~/.herdr/worktrees/<repo>/<branch-slug>` by default) ([CLI reference](https://herdr.dev/docs/cli-reference/)).

**Agent-to-agent control.** Both now expose structured control surfaces so agents can coordinate other agents: Herdr through its socket API and skill ([agent skill](https://herdr.dev/docs/agent-skill/)), and Ferryx through `ferryx-cli agents`, `ferryx-cli mcp`, and OSC 7501 ([agent control](/docs/agent-control/)).

## What Herdr does better

Herdr runs anywhere a terminal does as one lightweight binary with zero GUI dependencies, works seamlessly inside your existing terminal emulator over plain SSH, ships a plugin marketplace, enjoys massive community adoption, and uses an Apache-2.0 license (with an explicit patent grant).

## When Herdr is the better choice

If you live in the terminal, already love your terminal emulator, mostly work over plain SSH, or prefer Apache-2.0's explicit patent grant, Herdr is the better choice.

Ferryx is the better fit when you want a dedicated desktop workspace with a native WGPU surface, Chromium browser tabs beside panes, a zero-read Agent Vault, peer-to-peer remote desktop and computer use, and an integrated multi-channel supervisor.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
