---
title: "Ferryx vs Tern: Two Rust Terminal Workspaces for Agents"
description: Tern is Stencil's Rust-native terminal workspace in closed beta, with native blocks and Luau plugins. Compare it with Ferryx on sessions, remote access and licensing.
draft: false
---

[Tern](https://stencil.so/tern) is a Rust-native terminal workspace from Stencil, in closed beta, with a session daemon, native "blocks" beside the shell and a Luau plugin SDK. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace built in Rust on Tauri v2 for running several CLI coding agents side by side. Both skip a bundled Chromium and both keep sessions in a daemon; they differ in how far each goes beyond the terminal, and in how you can get them.

Facts as of 2026-12-08: checked on 2026-12-08 against the [Tern site](https://stencil.so/tern), the [Tern Plugin SDK docs](https://docs.stencil.so/tern/) and its [architecture page](https://docs.stencil.so/tern/concepts/architecture.html), and the [tern-sdk repository](https://github.com/stencil-hq/tern-sdk). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Tern |
| :--- | :--- | :--- |
| Availability | Public releases on GitHub | Closed beta with a waitlist ([stencil.so/tern](https://stencil.so/tern)) |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | Desktop windows, an iOS client and a web tab are documented ([architecture](https://docs.stencil.so/tern/concepts/architecture.html)); the desktop operating systems are not stated by the project |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | Rust native workspace, no bundled Chromium ([stencil.so/tern](https://stencil.so/tern)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Shows the omp agent drawn natively ([stencil.so/tern](https://stencil.so/tern)); support for other agent CLIs is not stated by the project |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([stencil.so/tern](https://stencil.so/tern)) |
| After a restart | Closing the window keeps sessions; a daemon or host restart ends processes, and supported agents resume their conversation in a new pane | After a reboot every pane comes back in its directory over its old scrollback, with omp mid-conversation ([stencil.so/tern](https://stencil.so/tern)) |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | `tern remote serve` over QUIC, servers reachable with Tailscale; desktop, iPhone and browser tab share one session ([stencil.so/tern](https://stencil.so/tern)) |
| License | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | App license not stated by the project; the plugin SDK is MIT ([tern-sdk](https://github.com/stencil-hq/tern-sdk)) |

## Where the two actually differ

**How much lives beside the shell.** Tern treats the terminal as one block among many: its site lists a browser that its agent can drive, a files block where Markdown edits like a document, a git block with line staging, a SQLite browser, Jupyter notebooks, a kanban board over `TODO.md`, a task manager and screen sharing ([stencil.so/tern](https://stencil.so/tern)). Programs can also describe native UI over the Tern Surface Protocol. Ferryx stays closer to a terminal: panes, splits, native WebView browser tabs and managed worktrees, with files opening as read-only previews.

**Extending it.** Tern plugins are Luau packages with a host half in the session daemon and a window half in each window ([architecture](https://docs.stencil.so/tern/concepts/architecture.html)). Ferryx has no plugin system.

**Sessions.** Both keep panes in a daemon so a window can quit without killing them. Tern says a reboot brings every pane back with its scrollback. On Ferryx a daemon or host restart ends the processes, and the conversation of a supported agent is resumed in a new pane.

**Getting it.** Tern is in closed beta and admits people from a waitlist. Ferryx publishes builds for macOS, Windows and Linux on its releases page.

## What Tern does better

Tern's native blocks and its Surface Protocol let agents and CLIs draw diagrams, math and live pages without a web stack, and its plugin SDK is documented in depth. Its reboot story, panes back with scrollback, goes further than Ferryx's resume-in-a-new-pane. If you want a git client, notebook and board in the same window as your shell, Tern covers more of that than Ferryx does.

## When Tern is the better choice

Pick Tern if you want a scriptable, plugin-driven workspace that replaces several desktop apps and you can wait for a beta invite. Ferryx fits better when you want a build you can install today on all three desktop platforms, managed git worktrees per agent, and status detection for many CLI agents.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
