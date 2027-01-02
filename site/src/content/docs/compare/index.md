---
title: "Ferryx Alternatives: AI Terminals Compared"
description: "Compare Ferryx with Orca, T3 Code, Paseo, Zeron, cmux, Conductor, Tern, Rex, Ovis, Warp, and more: architecture, worktrees, remote access, and licensing."
---

Ferryx is an MIT-licensed open-source desktop terminal built for engineers who run AI coding agents. It is open source under the MIT License (with a separate `TRADEMARK.md`), written in Rust on Tauri v2, and still early software on calendar-versioned releases. If you are weighing it against the alternatives, each link below goes to a standalone comparison page. Every page states its facts plainly, marks when they were verified, and includes an honest section on what the other tool does better.

## What Ferryx is

A headless Rust PTY daemon owns the pseudoterminals, so closing or reloading the GUI does not kill running agent processes; a 512 KiB ring buffer with monotonic sequence numbers replays whatever output you missed when you reconnect, and a durable continuity store reopens interrupted shells and resumes supported agents after crashes or reboots. Managed worktrees get git isolation: each one lives in `.ferryx-worktrees/<workspace-id>/<slug>` on a branch named `ferryx/<workspace-id>/<slug>`, jailed to the repository root. On-demand Chromium (CEF) browser tabs can split beside terminal panes with `ferryx-browser` MCP control, `ferryx-vault` brokers secrets without exposing them to agents, and `ferryx-rd` adds peer-to-peer remote desktop and cross-platform agent computer use. A Tauri v2 mobile companion (`com.ferryx.mobile`, store release pending) pairs over an end-to-end encrypted relay or direct QUIC with native APNs/FCM push, Live Activities, and CarPlay/Android Auto. Underneath, `libghostty-vt` parses terminal output and WGPU renders it on a native child surface, with no Electron involved. Builds ship as a macOS arm64 DMG, a Windows x64 Microsoft Store package or installer, and AppImage and `.deb` packages on Linux, plus headless `ferryx-cli` binaries.

Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and `main` as of 2027-01-02; each comparison page carries its own check date. These details change quickly, so check each vendor's site for the current state.

## Check your agent's own flag first

If you run one agent from one vendor, you may not need a separate tool at all. As of 2026-10-24:

- Claude Code creates and isolates its own worktrees with `claude --worktree <name>`, under `.claude/worktrees/<name>/` on a `worktree-<name>` branch ([code.claude.com/docs/en/worktrees](https://code.claude.com/docs/en/worktrees)).
- Claude Code Remote Control drives a local session from a browser or phone, on Pro, Max, Team, and Enterprise plans only, with API keys not supported ([code.claude.com/docs/en/remote-control](https://code.claude.com/docs/en/remote-control)).
- The Codex desktop app runs chats in managed worktrees under `$CODEX_HOME/worktrees` in detached HEAD, and Handoff moves a chat between Local and Worktree ([learn.chatgpt.com/docs/environments/git-worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees)).

[Running parallel AI coding agents](/use-cases/parallel-ai-agents/) covers what those flags leave over when you mix vendors.

## At a glance

| Tool | What it is | License | Facts checked |
| :--- | :--- | :--- | :--- |
| [Orca](/compare/orca/) | Electron agent IDE with editor, diff annotation, and Orchestrator V3 ([README](https://github.com/stablyai/orca#readme)) | MIT ([repo](https://github.com/stablyai/orca)) | [2027-01-02](https://github.com/stablyai/orca/releases/tag/v1.4.329) |
| [T3 Code](/compare/t3-code/) | Agent control plane with desktop, web and phone clients ([README](https://github.com/pingdotgg/t3code)) | MIT ([LICENSE](https://github.com/pingdotgg/t3code/blob/main/LICENSE)) | [2027-01-02](https://github.com/pingdotgg/t3code/releases/tag/v0.1.18) |
| [Paseo](/compare/paseo/) | Multi-device agent workspace with Electron and experimental native GPUI desktop apps ([README](https://github.com/getpaseo/paseo)) | Apache-2.0 ([LICENSE](https://github.com/getpaseo/paseo/blob/main/LICENSE)) | [2027-01-02](https://github.com/getpaseo/paseo/releases/tag/v0.23.3) |
| [Zeron](/compare/zeron/) | Native Rust (`zgx`) control plane for coding agents with optional sync ([README](https://github.com/zeronsh/zeron)) | MIT ([LICENSE](https://github.com/zeronsh/zeron/blob/main/LICENSE)) | [2027-01-02](https://github.com/zeronsh/zeron/releases/tag/v0.3.41) |
| [MonoCode](/compare/monocode/) | Coding-agent GUI with direct P2P QUIC mobile link, shifting to a Rust/GPUI v2 rewrite ([README](https://github.com/hardbeat920/monocode)) | MIT ([LICENSE](https://github.com/hardbeat920/monocode/blob/main/LICENSE)) | [2027-01-02](https://github.com/hardbeat920/monocode/releases/tag/v0.16.0) |
| [Emdash](/compare/emdash/) | Parallel agent workspace with issue intake (Classic OSS) and cloud team platform (2.0) ([README](https://github.com/generalaction/emdash)) | Apache-2.0 for Classic ([LICENSE](https://github.com/generalaction/emdash/blob/main/LICENSE.md)) | [2027-01-02](https://github.com/generalaction/emdash/releases/tag/v1.2.35) |
| [Capy](/compare/capy/) | Cross-platform desktop bridge to cloud microVMs, agent swarms and macOS computer use ([capy.ai](https://capy.ai/)) | Proprietary; open-source license not stated by the project ([capy.ai](https://capy.ai/)) | [2027-01-02](https://capy.ai/) |
| [cmux](/compare/cmux/) | Native macOS agent terminal on libghostty with Iroh relay and extensions ([README](https://github.com/manaflow-ai/cmux#readme)) | App GPL-3.0-or-later; server software BUSL-1.1 ([README](https://github.com/manaflow-ai/cmux#license)) | [2027-01-02](https://github.com/manaflow-ai/cmux/releases/tag/v0.65.2.2) |
| [Conductor](/compare/conductor/) | Mac app for parallel agents in worktrees, plus paid Conductor Cloud ([conductor.build](https://www.conductor.build/)) | Closed source; open-source license not stated by the project ([pricing](https://www.conductor.build/pricing)) | [2027-01-02](https://www.conductor.build/changelog) |
| [Tern](/compare/tern/) | Stencil's MIT open-source Rust-native terminal workspace with native blocks and Luau plugins ([repo](https://github.com/stencil-hq/tern)) | MIT ([repo](https://github.com/stencil-hq/tern)) | [2027-01-02](https://github.com/stencil-hq/tern/releases/tag/v1.0.8) |
| [Rex](/compare/rex/) | Superlogical's libghostty terminal and multiplexer server, GA free across desktop and iOS ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) | Free ([download](https://www.superlogical.com/rex/download)); license not stated by the project | [2027-01-02](https://www.superlogical.com/rex/changelog) |
| [Ovis](/compare/ovis/) | Desktop, phone and browser client for agents, on herdr and its own `pty-sidecar` ([README](https://github.com/ovis-sh/ovis)) | MIT ([LICENSE](https://github.com/ovis-sh/ovis/blob/main/LICENSE)) | [2027-01-02](https://github.com/ovis-sh/ovis/releases/tag/v0.6.0) |
| [Doriterm](/compare/doriterm/) | Encrypted mesh of your machines' terminals on herdr-core ([README](https://github.com/sisyphuslabs/doriterm)) | AGPL-3.0 ([LICENSE](https://github.com/sisyphuslabs/doriterm/blob/dev/LICENSE)) | [2027-01-02](https://github.com/sisyphuslabs/doriterm/releases/tag/v0.1.193) |
| [Herdr](/compare/herdr/) | Rust TUI multiplexer that runs inside your terminal ([README](https://github.com/herdrdev/herdr#readme)) | Apache-2.0 ([repo](https://github.com/herdrdev/herdr)) | [2027-01-02](https://github.com/herdrdev/herdr/releases/tag/v0.9.5) |
| [GOAT 2](/compare/goat-2/) | Bot-first agent environment with a Rust host and an encrypted machine mesh ([README](https://github.com/goat-si/goat)) | MIT ([LICENSE](https://github.com/goat-si/goat/blob/goat2/LICENSE)) | [2027-01-02](https://github.com/goat-si/goat/releases/tag/goat2-v0.1.6) |
| [Warp](/compare/warp/) | Commercial terminal, agent CLI, and cloud agent platform ([warp repo](https://github.com/warpdotdev/Warp)) | Client AGPL-3.0, UI crates MIT; server closed ([README](https://github.com/warpdotdev/Warp)) | [2027-01-02](https://github.com/warpdotdev/Warp) |
| [Wave Terminal](/compare/wave-terminal/) | Desktop terminal with panels beside it ([waveterm.dev](https://waveterm.dev/)) | Apache-2.0 ([waveterm repo](https://github.com/wavetermdev/waveterm)) | [September 2026](https://github.com/wavetermdev/waveterm) |
| [Crystal (Nimbalyst)](/compare/crystal/) | Desktop app for parallel agents in git worktrees; last repo push Feb 2026 ([repo](https://github.com/stravu/crystal)) | MIT ([repo](https://github.com/stravu/crystal)) | [2027-01-02](https://github.com/stravu/crystal/releases/tag/v0.3.5) |
| [tmux and git worktree](/compare/tmux-git-worktree/) | The do-it-yourself pattern and the CLIs that automate it ([tmux](https://github.com/tmux/tmux), [workmux](https://github.com/raine/workmux)) | tmux ISC ([COPYING](https://github.com/tmux/tmux/blob/master/COPYING)); tools MIT or Apache-2.0 ([workmux](https://github.com/raine/workmux), [worktrunk](https://github.com/max-sixty/worktrunk), [lazyworktree](https://github.com/chmouel/lazyworktree), [tmux-worktree](https://github.com/denesbeck/tmux-worktree)) | [September 2026](https://github.com/tmux/tmux) |
| [Ghostty](/compare/ghostty/) | Terminal emulator whose parser Ferryx embeds ([ghostty.org](https://ghostty.org/)) | MIT ([repo](https://github.com/ghostty-org/ghostty)) | [September 2026](https://github.com/ghostty-org/ghostty) |

## The comparisons

- [Ferryx vs Orca](/compare/orca/). Orca is an MIT-licensed Electron agent IDE with an editor, diff annotation, design mode, and Orchestrator V3. The page weighs how much IDE you want around your agents against a daemon-backed terminal workspace.
- [Ferryx vs T3 Code](/compare/t3-code/). T3 Code turns agents into structured chat threads with a review-to-pull-request flow, per-turn git checkpoints, and native phone apps. The page weighs threads against each agent's own terminal UI.
- [Ferryx vs Paseo](/compare/paseo/). Paseo pairs an Apache-2.0 Node daemon with Electron, an experimental native GPUI desktop preview, web, and Expo mobile clients, plus three-mode per-message rewind.
- [Ferryx vs Zeron](/compare/zeron/). Zeron is a native Rust (`zgx`) control plane with a hot-reloading Luau UI, optional multi-device sync, and native iOS and Android apps.
- [Ferryx vs MonoCode](/compare/monocode/). MonoCode links phones to desktops over direct P2P QUIC with no relay and is rebuilding v2 in native Rust and GPUI.
- [Ferryx vs Emdash](/compare/emdash/). Emdash Classic focuses on local/SSH worktrees, PR workflows, and Linear/Jira/GitHub issue intake while Emdash 2.0 moves toward cloud teams.
- [Ferryx vs Capy](/compare/capy/). Capy bridges local folders and cloud microVMs for parallel agent swarms and macOS computer use behind a proprietary desktop client.
- [Ferryx vs cmux](/compare/cmux/). cmux is a native macOS agent terminal on libghostty with notification rings, an agent-scriptable browser, and extensions. The page covers platforms, session survival, and when a Mac-only tool is the right call.
- [Ferryx vs Conductor](/compare/conductor/). Conductor is a macOS app with paid cloud workspaces and long-running Conductors. The page covers platform availability, session ownership, and BYO vs hosted sandboxes.
- [Ferryx vs Tern](/compare/tern/). Tern launched as MIT 1.0 open source in December 2026: a Rust-native workspace with native blocks, Luau plugins, post-quantum QUIC remote, and reboot scrollback restore.
- [Ferryx vs Rex](/compare/rex/). Rex is Superlogical's free GA libghostty terminal and multiplexer server with open program-status and restart protocols across macOS, Linux, FreeBSD, Windows, and iOS/iPadOS.
- [Ferryx vs Ovis](/compare/ovis/). Ovis lets you answer agents from a phone, desktop, or browser, adds Chrome sign-in handoff and usage-limit auto-resume, and runs on herdr or its own `pty-sidecar`.
- [Ferryx vs Doriterm](/compare/doriterm/). Doriterm links every machine you own into an account-free end-to-end encrypted mesh on top of herdr-core under AGPL-3.0.
- [Ferryx vs Herdr](/compare/herdr/). Herdr is a Rust TUI multiplexer that runs inside your existing terminal. The page compares a terminal multiplexer with a desktop window on sessions, remote machines, and worktrees.
- [Ferryx vs GOAT 2](/compare/goat-2/). GOAT 2 runs agents as bots and threads on a Rust host, linked across machines by an encrypted mesh, now shipping `v0.1.6` builds.
- [Ferryx vs Warp](/compare/warp/). Warp open-sourced its client under AGPL-3.0 and sells a terminal, an agent CLI, and cloud infrastructure for agent fleets.
- [Ferryx vs Wave Terminal](/compare/wave-terminal/). A side-by-side of two desktop terminals: where they overlap, what only one of them does, and who each one suits.
- [Ferryx vs Crystal](/compare/crystal/). Crystal, also known as Nimbalyst, compared on source availability, architecture, and maintenance activity.
- [Ferryx vs tmux and git worktree](/compare/tmux-git-worktree/). The do-it-yourself route of tmux sessions across git worktrees, plus the CLIs that already automate it, weighed against what a desktop workspace handles for you.
- [Ferryx and Ghostty](/compare/ghostty/). Not a competition. Ferryx parses terminal output with `libghostty-vt`, so this page explains how the two projects relate rather than picking a winner.

One rule across all these pages: no unmeasured performance claims. You will find licensing, architecture, and workflow facts here, not benchmark numbers.

If you would rather skip the comparisons and try Ferryx, builds are on the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
