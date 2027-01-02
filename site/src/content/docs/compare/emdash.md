---
title: "Ferryx vs Emdash: Local Daemon Workspace or Issue-to-PR Agent App"
description: "Emdash Classic is an Apache-2.0 parallel agent workspace with issue-tracker intake, while Emdash 2.0 moves to cloud teams. Compare it with Ferryx."
draft: false
---

[Emdash](https://github.com/generalaction/emdash) (now branded **Emdash Classic** in its open-source repository) is an Apache-2.0 Electron desktop app for running coding agents in parallel git worktrees locally or over SSH, with built-in diff review, pull-request creation, and issue intake from Linear, Jira, GitHub, and GitLab. In November 2026 General Action announced **Emdash 2.0**, shifting active feature work toward a cloud-enabled team platform ([emdash.com](https://emdash.com/)). [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed Rust/Tauri terminal workspace focused on local and paired-host daemon reliability, native terminals, and multi-device control.

Facts as of 2027-01-02: checked on 2027-01-02 against the Emdash [README](https://github.com/generalaction/emdash), [LICENSE.md](https://github.com/generalaction/emdash/blob/main/LICENSE.md), release [v1.2.35](https://github.com/generalaction/emdash/releases/tag/v1.2.35) (2026-12-30), and [emdash.com](https://emdash.com/). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Emdash (Classic & 2.0) |
| :--- | :--- | :--- |
| Platforms | macOS arm64, Windows x64, Linux x64, headless `ferryx-cli`, Tauri mobile (store pending) | macOS, Windows, and Linux desktop app ([README](https://github.com/generalaction/emdash)); Emdash 2.0 adds a cloud team platform ([emdash.com](https://emdash.com/)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal | Electron desktop app + `workspace-server` daemon with `node-pty` and xterm.js 6 ([repo](https://github.com/generalaction/emdash)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501); hidden-pane `PaneHost` supervisor across macOS, Linux, and Windows | ACP-first (`@agentclientprotocol/sdk`) plus TUI agents in PTYs with hooks ([repo](https://github.com/generalaction/emdash)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | One git worktree and branch per task, locally or over SSH ([README](https://github.com/generalaction/emdash)) |
| Review, PR & issues | Read-only PR/CI badges and GitHub issue to worktree; no built-in diff viewer, PR creation, or Jira/Linear intake | Built-in diff view, PR creation, CI checks and merge, plus Linear, Jira, GitHub and GitLab issue intake ([README](https://github.com/generalaction/emdash)) |
| Remote & mobile | End-to-end encrypted relay + P2P QUIC + SSH; Tauri mobile companion with native push (store pending) | SSH/SFTP to your own machines in Classic ([README](https://github.com/generalaction/emdash)); mobile app and push notifications not stated by the project |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | Apache-2.0 for Emdash Classic ([LICENSE.md](https://github.com/generalaction/emdash/blob/main/LICENSE.md)); Emdash 2.0 cloud license not stated by the project |

## Where the two actually differ

**Ticket-to-PR workflow vs. terminal-and-daemon workspace.** Emdash Classic wraps each task from issue tracker intake (Linear, Jira, GitHub) through diff inspection, CI checks, and PR merge. Ferryx intentionally dropped its built-in diff viewer and Git write UI in December 2026 so review and commits stay in your editor or CLI, focusing instead on persistent terminals, cross-machine continuity, and agent tooling.

**Mobile and remote reach.** Emdash Classic covers remote machines over SSH/SFTP and has no mobile companion or push alerts. Ferryx pairs headless Linux/macOS/Windows machines over an outbound end-to-end encrypted relay and direct QUIC, adds a mobile companion with native APNs/FCM push and Live Activities, and ships Slack/Discord/Telegram supervisor channels.

**Product direction.** Emdash's open-source Classic repo now receives maintenance releases while new feature investment moves to cloud-oriented Emdash 2.0. Ferryx stays local-first with self-hostable relays and BYO cloud sandboxes (`ferryx-cli cloud`).

## What Emdash does better

Emdash Classic gives you an Apache-2.0, batteries-included issue-to-PR loop: pick a Linear or Jira ticket, spin up a worktree agent over ACP, inspect diffs, watch CI checks, and merge a PR without leaving the window.

## When Emdash is the better choice

Choose Emdash if your daily loop is driven by Linear/Jira tickets and in-app diff review and PR merging, or if you want Apache-2.0's patent grant or a hosted team cloud (Emdash 2.0). Choose Ferryx if you want a native `libghostty-vt`/WGPU terminal without Electron, daemon-to-daemon upgrade survival, off-LAN relay/mobile alerts, an agent-drivable Chromium browser, a zero-read secret vault, or cross-platform remote desktop.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
