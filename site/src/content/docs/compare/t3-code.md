---
title: "Ferryx vs T3 Code: Terminal Workspace or Agent Control Plane"
description: T3 Code is an MIT-licensed control plane for coding agents with desktop, web and phone clients. Compare it with Ferryx on architecture, worktrees and remote access.
draft: false
---

[T3 Code](https://github.com/pingdotgg/t3code) is the open-source control plane for coding agents from T3 Tools: it runs the agents on your machine, gives them one chat interface, and lets you approve the next step from your phone. The source is MIT-licensed, with a separate trademark policy. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace where each agent runs in its own terminal pane, optionally in its own git worktree.

Facts as of 2026-12-08: checked on 2026-12-08 against the T3 Code [README](https://github.com/pingdotgg/t3code), its [source control](https://github.com/pingdotgg/t3code/blob/main/docs/user/source-control.md) and [remote access](https://github.com/pingdotgg/t3code/blob/main/docs/user/remote-access.md) docs, the desktop [package.json](https://github.com/pingdotgg/t3code/blob/main/apps/desktop/package.json) and release [v0.1.15](https://github.com/pingdotgg/t3code/releases/tag/v0.1.15) (2026-12-08). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | T3 Code |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | macOS, Windows and Linux desktop; a `t3` CLI; web app; iOS and Android apps ([README](https://github.com/pingdotgg/t3code)) |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | Electron desktop app (`electron` 44.10.1 in [package.json](https://github.com/pingdotgg/t3code/blob/main/apps/desktop/package.json)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Claude Code, Codex, OpenCode, Grok Build, Antigravity, Kiro, Pi, Muse Code, fx and any ACP agent ([README](https://github.com/pingdotgg/t3code)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | Each thread can work in its own worktree ([README](https://github.com/pingdotgg/t3code)); naming not stated by the project |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | LAN, Tailscale or the account-based T3 Connect relay ([remote access](https://github.com/pingdotgg/t3code/blob/main/docs/user/remote-access.md)); end-to-end encryption on T3 Connect is not stated by the project |
| License | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | MIT for source code; trademarks not included ([README](https://github.com/pingdotgg/t3code)) |

## Where the two actually differ

**Threads or terminals.** T3 Code turns each agent into a chat thread: you can change models mid-thread and have Claude hand a task to Codex. Ferryx keeps each agent's own terminal UI in a pane and detects its status from the output.

**Git workflow.** T3 Code carries a thread from worktree through reviewing the diff to commit, push and pull request inside the app, across several forges. Ferryx's focus is isolating each agent in a managed worktree with its own terminal. From the next release after v2026.1214.3, the Ferryx desktop app has no diff view or commit buttons: you read an agent's changes in your editor or with `git diff`. The phone client keeps commit, push, land, pull request creation and squash merge for a worktree, each behind a confirmation sheet, without showing the diff.

**Remote.** T3 Code connects over your local network, Tailscale, or T3 Connect, which links devices through an account without port forwarding. Ferryx's remote client goes through an end-to-end encrypted relay or a direct QUIC path between paired machines.

## What T3 Code does better

T3 Code ships native iOS and Android apps, a web client, one-button pull requests, MCP for outside agents, and a broad agent list. Its MIT license is OSI open source, which the Ferryx License is not.

## When T3 Code is the better choice

Choose T3 Code if you want agents as chat threads with a full review-to-pull-request flow and native phone apps. Ferryx fits better when you want each agent's real terminal UI, a desktop app without a bundled Chromium, and sessions owned by a background daemon.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
