---
title: "Ferryx vs Ovis: Desktop Workspace or Phone-First Agent Client"
description: Ovis is an MIT-licensed desktop, phone and browser client for coding agents built on herdr. Compare it with Ferryx on remote access, alerts and licensing.
draft: false
---

[Ovis](https://github.com/ovis-sh/ovis) lets you chat with Claude Code, Codex, and other agents running on your computer from a desktop app, phone, or browser, and answer them with a tap. Built on [herdr](https://github.com/herdrdev/herdr) and now shipping its own `pty-sidecar` (`v0.6.0`), it is MIT-licensed. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace in Rust on Tauri v2 whose own daemon owns terminals, managed git worktrees, a zero-read Agent Vault, and remote desktop streams.

Facts as of 2027-01-02: checked on 2027-01-02 against the Ovis [README](https://github.com/ovis-sh/ovis), its [user guide](https://github.com/ovis-sh/ovis/blob/main/docs/guide.md), and release [v0.6.0](https://github.com/ovis-sh/ovis/releases/tag/v0.6.0) (2026-12-31) plus `pty-sidecar` builds ([releases](https://github.com/ovis-sh/ovis/releases)). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Ovis |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli`, Tauri mobile (store pending) | Desktop app for Mac (Apple Silicon and Intel), Windows and Linux; published iPhone and Android apps; any browser ([README](https://github.com/ovis-sh/ovis), [v0.6.0](https://github.com/ovis-sh/ovis/releases/tag/v0.6.0)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal; custom DOM grid on mobile | Electron desktop app built on herdr plus its own `pty-sidecar` ([README](https://github.com/ovis-sh/ovis), [releases](https://github.com/ovis-sh/ovis/releases)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501) + Chat View + hidden-pane `PaneHost` supervisor | Claude Code, Codex and more as a structured chat (real terminal always available), plus **auto-resume after usage-limit reset** ([README](https://github.com/ovis-sh/ovis), [v0.6.0](https://github.com/ovis-sh/ovis/releases/tag/v0.6.0)) |
| Worktrees & PRs | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to repo root; read-only PR/CI badges | Starts agents in new worktrees from sidebar and opens pull requests inside Ovis ([guide](https://github.com/ovis-sh/ovis/blob/main/docs/guide.md), [v0.6.0](https://github.com/ovis-sh/ovis/releases/tag/v0.6.0)); worktree naming not stated by the project |
| Browser | On-demand Chromium (CEF) tabs with `ferryx-browser` MCP, managed profiles, and sign-in handoff | Agents use web pages beside chat — including your own Chrome — and hand sign-in back to you ([v0.6.0](https://github.com/ovis-sh/ovis/releases/tag/v0.6.0)) |
| Remote & alerts | E2E encrypted Noise IK relay + P2P QUIC; native APNs/FCM + E2E Sealed Push + Live Activities + CarPlay + Slack/Discord/Telegram supervisor (store pending) | End-to-end encrypted optional Ovis relay, Tailscale, Wi-Fi or SSH; native push alerts plus ntfy, Slack, Discord, Telegram, or webhook forwarding ([guide](https://github.com/ovis-sh/ovis/blob/main/docs/guide.md)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | MIT ([README](https://github.com/ovis-sh/ovis)) |

## Where the two actually differ

**Mobile reach today vs. native desktop stack.** Both apps now support structured chat, tap-to-answer approval cards, native mobile push, and multi-channel messaging. Ovis is already published on iOS and Android plus any web browser, making away-from-desk access zero-friction today. Ferryx's Tauri mobile companion adds E2E Sealed Push, iOS Live Activities with lock-screen answers, and CarPlay/Android Auto in source, but its store publication is still pending (and its web client was retired in December 2026). On desktop, Ferryx avoids Electron and renders terminals natively via `libghostty-vt` and WGPU.

**Browser integration and usage-limit recovery.** Ovis `v0.6.0` lets agents drive pages inside your existing Chrome with sign-in handoff and automatically resumes an agent when a usage limit resets. Ferryx drives isolated Chromium (CEF) tabs with cookie import, sign-in handoff, and a zero-read Agent Vault (`ferryx-vault`), and tracks Claude/Codex quotas with automatic multi-account fallback routing (though single-account reset auto-resume is not yet wired).

**Expanded platform.** Ferryx adds cross-platform peer-to-peer remote desktop and agent computer use (`ferryx-rd`), disposable cloud sandboxes with a zero-secret HTTP proxy (`ferryx-cli cloud`), and standalone Mail & Calendar.

## What Ovis does better

Ovis ships published iPhone, Android, and browser clients you can install in minutes, lets agents reuse your existing Chrome session, automatically resumes agents after usage-limit resets, opens PRs in-app, supports ntfy/webhook alert forwarding, interoperates with `herdr`, and runs under MIT (like Ferryx).

## When Ovis is the better choice

Choose Ovis if you want a phone- and browser-ready companion you can install from app stores today, or if you already run `herdr`. Choose Ferryx when you spend your day on desktop and want native `libghostty-vt`/WGPU terminals without Electron, root-jailed managed worktrees, daemon upgrade handovers, a zero-read Agent Vault, or cross-platform remote desktop and computer use.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
