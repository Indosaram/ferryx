---
title: "Ferryx vs GOAT 2: Terminal Workspace or Bot-First Agent Environment"
description: GOAT 2 is a bot-first agent development environment with a Rust host, a thin Electron shell and an encrypted machine mesh. Compare it with Ferryx.
draft: false
---

[GOAT 2](https://github.com/goat-si/goat) is a bot-first agent development environment (ADE): long-lived bots sit in the foreground with worker threads beneath them, driven by a standalone Rust host and linked across machines by an encrypted mesh called Pen 2. It is MIT-licensed and currently ships nightly builds only. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace where each agent runs in a real terminal pane, optionally in its own git worktree.

Facts as of 2026-12-08: checked on 2026-12-08 against the GOAT 2 [README](https://github.com/goat-si/goat) on its `goat2` branch, the [Pen 2 guide](https://github.com/goat-si/goat/blob/goat2/pen/README.md) and the [goat2-releases](https://github.com/goat-si/goat2-releases/releases) feed (latest nightly `goat2-v0.1.0-nightly.20261208.2`, 2026-12-08). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | GOAT 2 |
| :--- | :--- | :--- |
| Release channel | Calendar-versioned releases | Nightly only while migration from GOAT 1 finishes; stable comes after acceptance ([README](https://github.com/goat-si/goat)) |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | macOS Apple Silicon, Linux x64 and arm64, Windows x64 and arm64; headless host installer ([README](https://github.com/goat-si/goat)) |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | Thin Electron window over a React UI, with the standalone Rust `goat2-host` ([README](https://github.com/goat-si/goat)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Codex, Claude Code, ACP agents, Cursor, OpenCode, Muse, Pi and OmO, driven through their CLIs and protocols ([README](https://github.com/goat-si/goat)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([README](https://github.com/goat-si/goat)) |
| Interface model | Terminal panes, one per agent | Bots with delegated worker threads, file-first thread logs ([README](https://github.com/goat-si/goat)) |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | Pen 2 end-to-end encrypted peer mesh with relay ciphertext forwarding; Expo iOS and Android companion ([README](https://github.com/goat-si/goat), [Pen 2](https://github.com/goat-si/goat/blob/goat2/pen/README.md)) |
| License | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | MIT ([README](https://github.com/goat-si/goat)) |

## Where the two actually differ

**Chat threads or terminals.** GOAT 2 drives agents through their structured interfaces, such as Codex `app-server` and Claude Code `stream-json`, and presents them as bots and threads with a runtime stamp of the CLI version, model, machine and permissions behind every run. Ferryx runs each agent's own terminal UI in a pane and reads its output to tell whether it is working, waiting on you or idle.

**Machines.** GOAT 2's Pen 2 mesh links laptops, desktops and headless servers into one fleet with OpenRaft coordination for placement across machines. Ferryx pairs machines through an account and a relay, upgrading a live session to a direct encrypted QUIC path when it can.

**Maturity.** GOAT 2 says so plainly: it ships nightly builds only while workflows migrate from GOAT 1, which stays available for anyone who needs a stable release. Ferryx publishes regular releases, and is itself early software.

## What GOAT 2 does better

GOAT 2 brings a lot Ferryx doesn't: synced Markdown memory, a progressive MCP control plane, Computer Use and a sandboxed browser helper, Slack and pluggable channels, and native companion apps on iOS and Android. Its MIT license matters if you need OSI open source, which the Ferryx License is not.

## When GOAT 2 is the better choice

Choose GOAT 2 if you think in bots and threads rather than terminals, want a fleet of your own machines behind one encrypted mesh, and are comfortable on nightly builds. Ferryx fits better when you want each agent's own terminal UI, managed worktrees per agent, and stable releases.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
