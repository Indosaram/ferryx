---
title: "Ferryx vs Rex: Agent Terminal Workspace or Terminal Multiplexer"
description: Rex is Superlogical's libghostty terminal with a built-in multiplexer server, session restore and open program protocols. Compare it with Ferryx.
draft: false
---

[Rex](https://www.superlogical.com/rex) is a terminal from Superlogical, the team behind Ghostty, built on libghostty with its own multiplexer: sessions run on a Rex server, local or remote, and any device picks them up where they are. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace for running coding agents in parallel, each optionally in its own git worktree. Both parse terminal output with libghostty and both keep sessions alive in a background process; Rex is a general terminal and multiplexer, Ferryx is built around agents and worktrees.

Facts as of 2026-12-08: checked on 2026-12-08 against the [Rex site](https://www.superlogical.com/rex), [What's Rex](https://www.superlogical.com/rex/docs/what-is-rex), the [download page](https://www.superlogical.com/rex/download), the [remote access docs](https://www.superlogical.com/rex/docs/linux/remote-access.md) and the [changelog](https://www.superlogical.com/rex/changelog) (latest entry Rex Server 1.0.2-preview.2, 7 Dec 2026). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Rex |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | Apps for macOS 15+, iPhone and iPad (iOS 26+), Windows in alpha; Linux and Android apps in development; server only on Linux, FreeBSD and Windows ([download](https://www.superlogical.com/rex/download)) |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | Native app per platform, built on libghostty ([rex](https://www.superlogical.com/rex)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Any program; programs report working, waiting or done through the Program Status Protocol, and an agent skill ships for Claude Code and Codex ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) |
| After a restart | Closing the window keeps sessions; a daemon or host restart ends processes, and supported agents resume their conversation in a new pane | A server restart brings back every session, tab and pane; supporting programs such as Claude Code start again where they left off ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | Clients connect over a Unix socket, SSH or Tailscale; the Tailscale path is plain HTTP encrypted by Tailscale ([remote access](https://www.superlogical.com/rex/docs/linux/remote-access.md)) |
| Price and license | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | Free ("Rex is free, forever"); license not stated by the project ([download](https://www.superlogical.com/rex/download)) |

## Where the two actually differ

**Multiplexer first.** Rex's core is a server that owns your shells and keeps their screens and history while no app is connected, and its clients connect to several servers at once. Ferryx's daemon does the same job on one machine, and paired machines reach each other through an account and relay.

**Restore.** Rex brings sessions, tabs and panes back after a server restart, and programs that tell Rex how to resume start again. On Ferryx a daemon or host restart ends the processes; supported agents resume their conversation in a new pane.

**Agents and worktrees.** Ferryx creates and names a git worktree per agent and ships status detection for many agent CLIs by reading their output. Rex leaves worktrees to you and asks programs to report their own status over an open protocol, with an agent skill so agents can open tabs and read results.

## What Rex does better

Rex's open protocols for program status and automatic restarts replace screen scraping with proper APIs, and its server runs on FreeBSD as well as Linux and Windows. It is free, has native iPhone and iPad apps, a universal clipboard across machines, and Lua configuration and scripting. If you want a terminal you can drive from scripts on any host, Rex goes further than Ferryx.

## When Rex is the better choice

Choose Rex if you want a fast native terminal and multiplexer across all your machines and manage git yourself. Ferryx fits better when you want worktree isolation per agent handled for you, and a desktop app on Linux today.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
