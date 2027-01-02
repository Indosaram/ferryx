---
title: "Ferryx vs Orca: Agent IDE or Daemon-Backed Terminal Workspace"
description: Orca is an Electron agent IDE with an editor, diff annotation and design mode. Compare it with Ferryx on architecture, sessions, worktrees and footprint.
draft: false
---

[Orca](https://github.com/stablyai/orca) is an MIT-licensed agent development environment from Stably AI that runs Codex, Claude Code, OpenCode, Pi, and other CLI agents side by side, each in its own git worktree, in either raw terminal or structured chat modes. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace built in Rust on Tauri v2 that shares the same core parallel-agent focus. They overlap more than almost any other pair on this site; the sharpest split is how much IDE you want around the terminal, the shell stack, and licensing.

Facts as of 2027-01-02: checked on 2027-01-02 against the Orca [README](https://github.com/stablyai/orca#readme), releases [v1.4.329](https://github.com/stablyai/orca/releases/tag/v1.4.329) (2026-12-31) and [android-v0.0.90](https://github.com/stablyai/orca/releases), and the linked issues; Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Orca ships almost daily, so re-check anything you plan to rely on.

## Availability at a glance

| | Ferryx | Orca |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli` | macOS (Apple Silicon and Intel), Windows `.exe`, Linux AppImage/AUR, plus self-updating headless Linux servers ([README](https://github.com/stablyai/orca#readme), [v1.4.329](https://github.com/stablyai/orca/releases/tag/v1.4.329)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU terminal; on-demand Chromium (CEF) browser tabs | Electron desktop app with detached PTY daemon and xterm.js 6 WebGL ([README](https://github.com/stablyai/orca#readme)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501) + hidden-pane `PaneHost` supervisor | Dual mode: any CLI agent in a PTY or structured SDK/`app-server`/ACP sessions, plus Orchestrator V3 and nested workers ([README](https://github.com/stablyai/orca#readme)) |
| Editor & diff | Unified read-only file previews (no editor, diff viewer, or Git commit UI on desktop or phone) | Built-in Monaco editor with autosave, inline diff annotation, edit diffs in chat, and multi-forge PR creation ([README](https://github.com/stablyai/orca#readme), [v1.4.329](https://github.com/stablyai/orca/releases/tag/v1.4.329)) |
| Mobile & bots | Tauri v2 iOS/Android companion with native APNs/FCM + Sealed Push + Live Activities + CarPlay (store pending); Slack/Discord/Telegram supervisor | Published iOS App Store app and Android builds (`android-v0.0.90`), own APNs push, and Telegram/Feishu bots ([releases](https://github.com/stablyai/orca/releases)) |
| Computer use & vault | Cross-platform `ferryx-rd` remote desktop & agent computer use (macOS/Win/Linux, local & paired hosts) + zero-read `ferryx-vault` | Background Mac computer-use plugins and browser design mode ([README](https://github.com/stablyai/orca#readme)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`); zero telemetry | MIT; PostHog telemetry with consent gate ([repo](https://github.com/stablyai/orca)) |

## Where the two actually differ

**How much IDE.** Orca is closer to a full IDE: it ships a Monaco editor with autosave, inline diff annotation that sends comments back to the agent, edit diffs directly in chat (`v1.4.329`), native GitHub and Linear boards, and browser design mode. Ferryx intentionally removed its diff viewer and Git commit/push UI from both desktop (December 15) and mobile (December 29) so code review and commits stay in your own editor or `git`, keeping unified read-only file previews and PR/CI status badges instead.

**Architecture and update survival.** Orca runs inside Electron with xterm.js WebGL; Ferryx uses Tauri v2 for UI chrome, draws desktop terminals natively with `libghostty-vt` and WGPU, and provisions Chromium (CEF) only for browser tabs. Both keep PTYs in a background daemon. Ferryx performs daemon-to-daemon upgrade handovers so PTYs stay alive across updates without leaving orphaned daemon generations behind (compare [orca#9138](https://github.com/stablyai/orca/issues/9138)).

**Security and cross-platform control.** Both now support Claude/Codex multi-account usage tracking, CLI agent control, and computer use. Ferryx differentiates on its daemon-hosted zero-read secret broker (`ferryx-vault`), cross-platform peer-to-peer remote desktop + computer use across macOS, Windows, and Linux (`ferryx-rd` MCP), and zero third-party telemetry.

## What Orca does better

Orca's design mode — clicking any element in Chromium to send HTML, CSS, and a cropped screenshot straight into an agent prompt ([docs](https://www.onorca.dev/docs/browser/design-mode)) — and inline diff annotation ([docs](https://www.onorca.dev/docs/review/annotate-ai-diff)) have no equivalent in Ferryx. Orca also gives every user pane dual PTY/structured mode, built-in editing, Linear/GitHub boards, published iOS/Android mobile apps, and a huge community (both tools are MIT-licensed).

## When Orca is the better choice

If you want one application that covers agents, editing, diff annotation, PR merging, Linear boards, design mode, and ready-to-install store mobile apps, Orca is the stronger choice.

Ferryx is the better fit when you prefer your own editor, want native `libghostty-vt`/WGPU terminals without Electron, care about daemon upgrade handovers and zero telemetry, or need cross-platform remote desktop/computer use and a zero-read Agent Vault.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
