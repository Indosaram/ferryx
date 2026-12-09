---
title: "Ferryx vs Zeron: Two Native Control Planes for Coding Agents"
description: Zeron is an MIT-licensed native Rust control plane for coding agents with optional multi-device sync. Compare it with Ferryx on architecture, sync and worktrees.
draft: false
---

[Zeron](https://github.com/zeronsh/zeron) is a native control plane for Claude Code, Codex, Cursor, Devin and other coding agents. Its desktop app is built on zgx, native Rust with a hot-reloading Luau UI, it runs locally by default, and signing in adds multi-device sync. It is MIT-licensed. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace where each agent runs in a terminal pane, optionally in its own git worktree. Neither bundles Chromium.

Facts as of 2026-12-08: checked on 2026-12-08 against the Zeron [README](https://github.com/zeronsh/zeron), its [ARCHITECTURE.md](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md) and release [v0.3.27](https://github.com/zeronsh/zeron/releases/tag/v0.3.27) (2026-12-08). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Zeron |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | macOS Apple silicon (13+), Windows, Linux; headless CLI on Linux; native iOS and Android clients ([README](https://github.com/zeronsh/zeron), [architecture](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md)) |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | zgx: native Rust host with a hot-reloading Luau UI ([README](https://github.com/zeronsh/zeron)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Claude Code, Codex, Cursor, OpenCode, Devin, Grok, Hermes, Pi, Antigravity, Muse Code and fx ([README](https://github.com/zeronsh/zeron)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | The engine owns repos and worktrees, with checkout-diff sync ([architecture](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md)) |
| After a restart | Closing the window keeps sessions; a daemon or host restart ends processes, and supported agents resume their conversation in a new pane | The headless installer runs the engine as a service that survives reboots; whether running agents resume is not stated by the project ([README](https://github.com/zeronsh/zeron)) |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | Optional sign-in syncs sessions through Cloudflare Durable Objects; devices on one account are trusted peers ([architecture](https://github.com/zeronsh/zeron/blob/main/ARCHITECTURE.md)); end-to-end encryption of synced data is not stated by the project |
| License | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | MIT ([README](https://github.com/zeronsh/zeron)) |

## Where the two actually differ

**Chat or terminal.** Zeron's engine runs agents and keeps sessions and workspace metadata as Loro CRDT documents, so you start an agent on one device and follow or drive it from another. Ferryx runs each agent's own terminal UI and reads its output for status.

**Sync model.** Zeron is local-only until you sign in; then devices on the same account can read and write each other's workspace files, and the README asks you to sign in only devices you trust. Ferryx pairs machines through an account and relays end-to-end encrypted traffic, with a direct QUIC path when both sides trust each other.

**Mobile.** Zeron ships native iOS and Android clients on a shared Rust core. Ferryx's mobile client is an authenticated web app.

## What Zeron does better

Zeron's native mobile apps, its plugin, template and theme support in a hot-reloading Luau UI, and its broad agent list are things Ferryx doesn't match. It works without any account or network by default, and its MIT license is OSI open source, which the Ferryx License is not.

## When Zeron is the better choice

Choose Zeron if you want agent conversations that follow you across devices, including native phone apps. Ferryx fits better when you want every agent's own terminal UI, with managed worktrees and an end-to-end encrypted relay.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
