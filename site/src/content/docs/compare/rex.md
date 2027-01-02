---
title: "Ferryx vs Rex: Agent Terminal Workspace or Terminal Multiplexer"
description: Rex is Superlogical's libghostty terminal with a built-in multiplexer server, session restore and open program protocols. Compare it with Ferryx.
draft: false
---

[Rex](https://www.superlogical.com/rex) is a terminal and client-server multiplexer from Superlogical (the team behind Ghostty) that exited waitlist to general availability on 2026-12-03. Sessions live on a Rex server, local or remote, and clients on desktop or iOS/iPadOS pick them up seamlessly. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace for running coding agents in parallel, each optionally in its own git worktree. Both parse terminal output with `libghostty` and both support the OSC 7501 Program Status Protocol; Rex is a general-purpose terminal and multiplexer, while Ferryx is built around agent orchestration, worktrees, and security tooling.

Facts as of 2027-01-02: checked on 2027-01-02 against the [Rex site](https://www.superlogical.com/rex), [What's Rex](https://www.superlogical.com/rex/docs/what-is-rex), the [download page](https://www.superlogical.com/rex/download), the [remote access docs](https://www.superlogical.com/rex/docs/linux/remote-access.md), and the [changelog](https://www.superlogical.com/rex/changelog). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Rex |
| :--- | :--- | :--- |
| Availability | Public releases on GitHub and Microsoft Store | Free general-availability downloads since 2026-12-03 ([download](https://www.superlogical.com/rex/download)) |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli`, Tauri mobile (store pending) | Native apps for macOS, iPhone, iPad, Windows, and Linux/FreeBSD server support ([download](https://www.superlogical.com/rex/download)) |
| Shell & terminal | Tauri v2 UI shell; `libghostty-vt` FFI + WGPU desktop terminal | Native per-platform app with built-in multiplexer server ([rex](https://www.superlogical.com/rex)) |
| Agents & status | Any CLI agent; status detection for <!-- agents:count -->16<!-- /agents:count -->, **OSC 7501**, hooks, `ferryx-cli agents` & MCP, plus hidden-pane `PaneHost` supervisor | Any program; reports working/waiting/done via the OSC 7501 Program Status Protocol, plus Lua scripting and agent skill ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) |
| After a restart | Closing the window keeps sessions; daemon handover survives upgrades; after crash/reboot Ferryx reopens shells & resumes supported agents | Server restarts bring back sessions, tabs, panes, and cooperating programs such as Claude Code ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) |
| Remote & mobile | E2E encrypted Noise IK relay (self-hostable) + P2P QUIC + SSH; Tauri mobile with native push (store pending) | Connects over Unix socket, SSH, or embedded Tailscale/Headscale ([remote access](https://www.superlogical.com/rex/docs/linux/remote-access.md)) |
| Price & license | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | Free ("Rex is free, forever"); source-code license not stated by the project ([download](https://www.superlogical.com/rex/download)) |

## Where the two actually differ

**General multiplexer vs. agent workspace.** Rex's core is a clean, general-purpose server that owns shells, scrollback, and clipboard across every host you connect to — including FreeBSD and iPadOS — with Lua scripting and embedded Tailscale/Headscale. Ferryx adopts the same OSC 7501 Program Status Protocol ([agent control](/docs/agent-control/)) and adds agent-specific workflows around it: root-jailed git worktrees per agent, multi-account quota routing, an agent-drivable Chromium (CEF) browser, a zero-read Agent Vault (`ferryx-vault`), cross-platform P2P remote desktop and computer use (`ferryx-rd`), and a Slack/Discord/Telegram supervisor.

**Source availability.** Rex is free to use but closed source; Ferryx is open source under the MIT License, including its self-hostable `ferryx-relay`.

## What Rex does better

Rex pioneered the open Program Status Protocol (OSC 7501) and automatic restart protocols, supports FreeBSD and native iPadOS/iOS apps today, embeds Tailscale/Headscale directly, provides a universal clipboard across machines, and offers Lua configuration and scripting in a lightweight free package.

## When Rex is the better choice

Choose Rex if you want a fast, free, native general-purpose terminal and multiplexer across macOS, Linux, FreeBSD, Windows, and iPhone/iPad and prefer managing git worktrees yourself. Choose Ferryx when you want source availability, managed worktree isolation per agent, multi-agent status detection and chat/supervisor views, a zero-read Agent Vault, or integrated browser and remote-desktop automation.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
