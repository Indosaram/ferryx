---
title: "Ferryx vs Ovis: Desktop Workspace or Phone-First Agent Client"
description: Ovis is an MIT-licensed desktop, phone and browser client for coding agents built on herdr. Compare it with Ferryx on remote access, alerts and licensing.
draft: false
---

[Ovis](https://github.com/ovis-sh/ovis) lets you chat with Claude Code, Codex and other agents running on your computer from a desktop app, a phone or a browser, and answer them with a tap. It is built on [herdr](https://github.com/herdrdev/herdr) and is MIT-licensed. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace whose own daemon owns the terminals, with managed git worktrees and a mobile web client.

Facts as of 2026-12-08: checked on 2026-12-08 against the Ovis [README](https://github.com/ovis-sh/ovis), its [user guide](https://github.com/ovis-sh/ovis/blob/main/docs/guide.md), the desktop [package.json](https://github.com/ovis-sh/ovis/blob/main/app/electron/package.json) and release [v0.5.15](https://github.com/ovis-sh/ovis/releases/tag/v0.5.15) (2026-12-03). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Ovis |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | Desktop app for Mac (Apple silicon and Intel), Windows and Linux; iPhone and Android apps; any browser ([README](https://github.com/ovis-sh/ovis)) |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | Electron desktop app (`electron` 45.2.2 in [package.json](https://github.com/ovis-sh/ovis/blob/main/app/electron/package.json)); built on herdr ([README](https://github.com/ovis-sh/ovis)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Claude Code, Codex and more as a chat, complete for Claude Code and thinner for others; the real terminal always works ([README](https://github.com/ovis-sh/ovis)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | Starts agents in a new worktree from the sidebar ([guide](https://github.com/ovis-sh/ovis/blob/main/docs/guide.md)); naming not stated by the project |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | Ovis relay, end-to-end encrypted and off until turned on; Tailscale, Wi-Fi or SSH without an account ([README](https://github.com/ovis-sh/ovis)) |
| Alerts | Desktop notifications and the macOS Dock badge | Push alerts, plus ntfy, Slack or Discord webhooks, a Telegram bot or JSON to any URL ([guide](https://github.com/ovis-sh/ovis/blob/main/docs/guide.md)) |
| License | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | MIT ([README](https://github.com/ovis-sh/ovis)) |

## Where the two actually differ

**Chat first.** Ovis reads an agent's session as a chat, folds a turn's commands and edits into one line, and turns approvals and questions into cards you answer with a tap. Ferryx shows the agent's own terminal and marks the pane as working, waiting on you or idle.

**Terminal runtime.** Ovis runs on herdr and can show the same live terminals as herdr and the Herdr app, so they work side by side. Ferryx runs its own PTY daemon with a replay buffer and a native WGPU renderer.

**Getting notified.** Ovis sends alerts to your phone even with the app closed, and can forward them to chat apps including Telegram. Ferryx notifies on the desktop.

## What Ovis does better

Ovis is built for answering agents away from your desk: native iPhone and Android apps, tap-to-answer approval cards, push alerts with action buttons, and alert forwarding to ntfy, Slack, Discord and Telegram. Its relay is end-to-end encrypted and optional, and its MIT license is OSI open source, which the Ferryx License is not.

## When Ovis is the better choice

Choose Ovis if you mostly need to follow and answer agents from your phone, or you already use herdr. Ferryx fits better when you spend your day at the desktop and want managed worktrees per agent and a native terminal renderer.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
