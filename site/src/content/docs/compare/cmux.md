---
title: "Ferryx vs cmux: A cmux Alternative for Windows and Linux"
description: cmux is a native macOS terminal for coding agents. Compare it with Ferryx on platforms, session survival, notifications, the browser, and remote work.
draft: false
---

[cmux](https://github.com/manaflow-ai/cmux) is a native macOS terminal from Manaflow, built in Swift and AppKit on top of `libghostty`, with vertical tabs, notification rings, and an extension ecosystem for AI coding agents. [Ferryx](https://github.com/Indosaram/ferryx) is a desktop terminal workspace written in Rust on Tauri v2 that also parses terminal output with `libghostty-vt`. The two share a terminal parsing core and a target user, and they split on which operating systems you can run, how sessions survive restarts, and how the relay is licensed.

Facts as of 2027-01-02: checked on 2027-01-02 against the cmux [README](https://github.com/manaflow-ai/cmux#readme), its latest stable release [v0.65.2.2](https://github.com/manaflow-ai/cmux/releases/tag/v0.65.2.2), recent `cmux-mobile-ffi` prereleases ([releases](https://github.com/manaflow-ai/cmux/releases)), and the linked issues; Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Both projects ship rapidly, so re-check anything you plan to rely on.

## Availability at a glance

| | Ferryx | cmux |
| :--- | :--- | :--- |
| macOS | arm64 DMG (Apple Silicon, signed and notarized) | Native Swift/AppKit app via DMG or Homebrew cask ([README](https://github.com/manaflow-ai/cmux#readme)) |
| Windows | [Microsoft Store](https://apps.microsoft.com/detail/9NLHQL5JNLM4) (signed) and x64 `.exe` installer | No desktop app; [Windows request #1012](https://github.com/manaflow-ai/cmux/issues/1012) tracks demand |
| Linux | AppImage and `.deb` (x86_64), plus headless `ferryx-cli` (x86_64 and arm64) | No desktop app; [Linux request #330](https://github.com/manaflow-ai/cmux/issues/330) tracks demand |
| Terminal core | `libghostty-vt` parser (FFI), WGPU native child renderer | `libghostty`, reads your existing Ghostty config ([README](https://github.com/manaflow-ai/cmux#readme)) |
| Browser & automation | On-demand Chromium (CEF) split tabs with `ferryx-browser` MCP/CLI, cookie import, plus cross-platform `ferryx-rd` computer use | Built-in scriptable browser ported from `agent-browser` with cookie import ([README](https://github.com/manaflow-ai/cmux#readme)) |
| License | MIT License (client, CLI, and self-hosted `ferryx-relay`; trademarks in `TRADEMARK.md`) | Client GPL-3.0-or-later; server/relay directories BUSL-1.1 ([LICENSE](https://github.com/manaflow-ai/cmux/blob/main/LICENSE)) |
| Remote & mobile | Outbound E2E encrypted relay + P2P QUIC, SSH workspaces, Tauri mobile companion (store pending) | `cmux ssh`, Iroh P2P/relay, iOS companion on TestFlight, and Cloud workspaces ([README](https://github.com/manaflow-ai/cmux#readme)) |

## Where the two actually differ

**Platforms.** This is the deciding fact for most people. cmux is a Mac app by design: the README sells it as "Native macOS app — Built with Swift and AppKit, not Electron," with [Linux #330](https://github.com/manaflow-ai/cmux/issues/330) and [Windows #1012](https://github.com/manaflow-ai/cmux/issues/1012) representing cross-platform demand. Ferryx ships a macOS arm64 DMG, a Windows x64 Microsoft Store package and installer, and Linux AppImage and `.deb` packages from one Rust codebase.

**Who owns the session.** In Ferryx a headless Rust PTY daemon owns the pseudoterminals and the window is only a client, so closing or reloading the GUI leaves agents running, daemon-to-daemon handover keeps PTYs across upgrades, and a 512 KiB ring buffer replays missed output or reports a gap if it wrapped. After a crash or host reboot, Ferryx reopens interrupted shells and resumes supported agent conversations. On cmux, users have requested full live process survival across app quits ([issue #1663](https://github.com/manaflow-ai/cmux/issues/1663), [issue #2823](https://github.com/manaflow-ai/cmux/issues/2823)).

**Agent status and browser automation.** Both tools highlight blocked agents and ship an agent-drivable browser beside terminals. cmux uses OSC 9/99/777 sequences, `cmux notify`, 29 `CMUX_AGENT_*` launch variables, and a scriptable browser ported from [agent-browser](https://github.com/vercel-labs/agent-browser). Ferryx ships status-detection manifests for <!-- agents:count -->16<!-- /agents:count --> agents, `agent-hook` reporters, OSC 7501 Program Status Protocol, presence-aware notification arbitration, and on-demand Chromium (CEF) tabs driven through `ferryx-browser` MCP and `ferryx-cli browser` alongside `ferryx-vault` and `ferryx-rd` computer use.

**Worktrees and relay licensing.** Both support managed git worktrees; Ferryx jails managed paths inside `.ferryx-worktrees/<workspace-id>/<slug>` before creation. On licensing, cmux publishes its desktop client and CLI under GPL-3.0-or-later while its relay and worker code is BUSL-1.1 (requiring a commercial license to self-host), whereas Ferryx licenses its client, CLI, and self-hostable `ferryx-relay` under the MIT License.

## What cmux does better

cmux is purpose-built for macOS: a Swift/AppKit shell that reads your existing Ghostty config directly, notification rings with `Cmd+Shift+U` jump-to-unread, `cmux claude-teams` native splits, an extension/theme ecosystem, a published iOS TestFlight client, hosted Cloud workspaces, and a GPL-3.0 desktop client.

## When cmux is the better choice

If you work exclusively on a Mac and want the most native Swift/AppKit terminal experience with a published iOS TestFlight app, hosted Cloud workspaces, and a GPL-3.0 desktop client, cmux is the stronger pick.

Ferryx is the better fit when the same workspace must run on Windows or Linux, when you want to self-host your relay without a commercial license, when agents must survive daemon upgrades, or when you want a built-in zero-read secret vault and cross-platform remote desktop.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
