---
title: "Ferryx Alternatives: AI Terminals Compared"
description: "Compare Ferryx with Warp, Wave Terminal, Conductor, Crystal, cmux, Orca, Herdr, tmux plus worktrees, and Ghostty: what each is and who it suits."
---

Ferryx is a source-available desktop terminal built for engineers who run AI coding agents. It's source-available under the Ferryx License, free for individuals and small companies, written in Rust on Tauri v2, and still early software on calendar-versioned releases. If you're weighing it against the alternatives, each link below goes to a standalone comparison page. Every page states its facts plainly, marks when they were verified, and includes an honest section on what the other tool does better.

## What Ferryx is

A headless Rust PTY daemon owns the pseudoterminals, so closing or reloading the GUI doesn't kill running agent processes; a ring buffer with monotonic sequence numbers replays whatever output you missed when you reconnect. Managed worktrees get git isolation: each one lives in `.ferryx-worktrees/<workspace-id>/<slug>` on a branch named `ferryx/<workspace-id>/<slug>`. Native WebView browser tabs can split beside terminal panes, and an authenticated mobile remote client renders sessions in a custom DOM grid, with no xterm.js dependency. Underneath, libghostty-vt parses terminal output and WGPU renders it on a native child surface, with no Electron involved. Builds ship as a macOS arm64 DMG, an x64 Windows installer, and AppImage and .deb packages on Linux.

Ferryx facts are from v2026.10.11.1; each comparison page carries its own check date. These details change quickly, so check each vendor's site for the current state.

## Check your agent's own flag first

If you run one agent from one vendor, you may not need a separate tool at all. As of 2026-10-24:

- Claude Code creates and isolates its own worktrees with `claude --worktree <name>`, under `.claude/worktrees/<name>/` on a `worktree-<name>` branch ([code.claude.com/docs/en/worktrees](https://code.claude.com/docs/en/worktrees)).
- Claude Code Remote Control drives a local session from a browser or phone, on Pro, Max, Team, and Enterprise plans only, with API keys not supported ([code.claude.com/docs/en/remote-control](https://code.claude.com/docs/en/remote-control)).
- The Codex desktop app runs chats in managed worktrees under `$CODEX_HOME/worktrees` in detached HEAD, and Handoff moves a chat between Local and Worktree ([learn.chatgpt.com/docs/environments/git-worktrees](https://learn.chatgpt.com/docs/environments/git-worktrees)).

[Running parallel AI coding agents](/use-cases/parallel-ai-agents/) covers what those flags leave over when you mix vendors.

## At a glance

| Tool | What it is | License | Facts checked |
| :--- | :--- | :--- | :--- |
| [Warp](/compare/warp/) | Commercial terminal, agent CLI, and cloud agent platform ([warp repo](https://github.com/warpdotdev/Warp)) | Client AGPL-3.0, UI crates MIT; server closed ([README](https://github.com/warpdotdev/Warp)) | [2026-10-24](https://github.com/warpdotdev/Warp) |
| [Wave Terminal](/compare/wave-terminal/) | Desktop terminal with panels beside it ([waveterm.dev](https://waveterm.dev/)) | Apache-2.0 ([waveterm repo](https://github.com/wavetermdev/waveterm)) | [September 2026](https://github.com/wavetermdev/waveterm) |
| [Conductor](/compare/conductor/) | Mac app for parallel agents in worktrees, plus paid Conductor Cloud ([conductor.build](https://www.conductor.build/)) | Closed source; open-source license not stated by the project ([pricing](https://www.conductor.build/pricing)) | [2026-10-24](https://www.conductor.build/docs/installation) |
| [Crystal (Nimbalyst)](/compare/crystal/) | Desktop app for parallel agents in git worktrees ([repo](https://github.com/stravu/crystal)) | MIT ([repo](https://github.com/stravu/crystal)) | [September 2026](https://github.com/stravu/crystal) |
| [cmux](/compare/cmux/) | Native macOS agent terminal on libghostty ([README](https://github.com/manaflow-ai/cmux#readme)) | App GPL-3.0-or-later; server software BSL 1.1 ([README](https://github.com/manaflow-ai/cmux#license)) | [2026-10-24](https://github.com/manaflow-ai/cmux/releases/tag/v0.65.2) |
| [Orca](/compare/orca/) | Electron agent IDE with editor and diff annotation ([README](https://github.com/stablyai/orca#readme)) | MIT ([repo](https://github.com/stablyai/orca)) | [2026-10-24](https://github.com/stablyai/orca/releases/tag/v1.4.239) |
| [Herdr](/compare/herdr/) | Rust TUI multiplexer that runs inside your terminal ([README](https://github.com/herdrdev/herdr#readme)) | Apache-2.0 ([repo](https://github.com/herdrdev/herdr)) | [2026-10-24](https://github.com/herdrdev/herdr/releases/tag/v0.9.5) |
| [tmux and git worktree](/compare/tmux-git-worktree/) | The do-it-yourself pattern and the CLIs that automate it ([tmux](https://github.com/tmux/tmux), [workmux](https://github.com/raine/workmux)) | tmux ISC ([COPYING](https://github.com/tmux/tmux/blob/master/COPYING)); tools MIT or Apache-2.0 ([workmux](https://github.com/raine/workmux), [worktrunk](https://github.com/max-sixty/worktrunk), [lazyworktree](https://github.com/chmouel/lazyworktree), [tmux-worktree](https://github.com/denesbeck/tmux-worktree)) | [September 2026](https://github.com/tmux/tmux) |
| [Ghostty](/compare/ghostty/) | Terminal emulator whose parser Ferryx embeds ([ghostty.org](https://ghostty.org/)) | MIT ([repo](https://github.com/ghostty-org/ghostty)) | [September 2026](https://github.com/ghostty-org/ghostty) |
| [Tern](/compare/tern/) | Stencil's Rust-native terminal workspace with native blocks, in closed beta ([stencil.so/tern](https://stencil.so/tern)) | App: not stated by the project; plugin SDK MIT ([tern-sdk](https://github.com/stencil-hq/tern-sdk)) | [2026-12-08](https://stencil.so/tern) |
| [GOAT 2](/compare/goat-2/) | Bot-first agent environment with a Rust host and an encrypted machine mesh ([README](https://github.com/goat-si/goat)) | MIT ([LICENSE](https://github.com/goat-si/goat/blob/goat2/LICENSE)) | [2026-12-08](https://github.com/goat-si/goat2-releases/releases) |
| [Rex](/compare/rex/) | Superlogical's libghostty terminal with a multiplexer server ([What's Rex](https://www.superlogical.com/rex/docs/what-is-rex)) | Free ([download](https://www.superlogical.com/rex/download)); license not stated by the project | [2026-12-08](https://www.superlogical.com/rex/changelog) |
| [Doriterm](/compare/doriterm/) | Encrypted mesh of your machines' terminals on herdr-core ([README](https://github.com/sisyphuslabs/doriterm)) | AGPL-3.0 ([LICENSE](https://github.com/sisyphuslabs/doriterm/blob/dev/LICENSE)) | [2026-12-08](https://github.com/sisyphuslabs/doriterm/releases/tag/v0.1.45) |
| [Zeron](/compare/zeron/) | Native Rust control plane for coding agents with optional sync ([README](https://github.com/zeronsh/zeron)) | MIT ([LICENSE](https://github.com/zeronsh/zeron/blob/main/LICENSE)) | [2026-12-08](https://github.com/zeronsh/zeron/releases/tag/v0.3.27) |
| [T3 Code](/compare/t3-code/) | Agent control plane with desktop, web and phone clients ([README](https://github.com/pingdotgg/t3code)) | MIT ([LICENSE](https://github.com/pingdotgg/t3code/blob/main/LICENSE)) | [2026-12-08](https://github.com/pingdotgg/t3code/releases/tag/v0.1.15) |
| [Ovis](/compare/ovis/) | Desktop, phone and browser client for agents, built on herdr ([README](https://github.com/ovis-sh/ovis)) | MIT ([LICENSE](https://github.com/ovis-sh/ovis/blob/main/LICENSE)) | [2026-12-08](https://github.com/ovis-sh/ovis/releases/tag/v0.5.15) |

## The comparisons

- [Ferryx vs Warp](/compare/warp/). Warp open-sourced its client under AGPL-3.0 and sells a terminal, an agent CLI, and cloud infrastructure for agent fleets. The page to read if you're weighing a mature commercial platform against early source-available software, or if OSI open source is a requirement.
- [Ferryx vs Wave Terminal](/compare/wave-terminal/). A side-by-side of two desktop terminals: where they overlap, what only one of them does, and who each one suits.
- [Ferryx vs Conductor](/compare/conductor/). Conductor's own install doc says it isn't available for Windows or Linux yet, so this page leads with platform availability, then covers local worktrees, session survival, agent support, and Conductor Cloud's paid sandboxes.
- [Ferryx vs Crystal](/compare/crystal/). Crystal, also known as Nimbalyst, compared on the same axes: source availability, architecture, and how each tool handles running agents.
- [Ferryx vs cmux](/compare/cmux/). cmux is a native macOS agent terminal on libghostty with notification rings and an agent-scriptable browser. The page covers platforms, session survival, and when a Mac-only tool is the right call.
- [Ferryx vs Orca](/compare/orca/). Orca is an Electron agent IDE with an editor, diff annotation, and design mode. The page weighs how much IDE you want around your agents against a lighter daemon-backed terminal workspace.
- [Ferryx vs Herdr](/compare/herdr/). Herdr is a Rust TUI multiplexer that runs inside your existing terminal. The page compares a terminal multiplexer with a desktop window on sessions, remote machines, and worktrees.
- [Ferryx vs tmux and git worktree](/compare/tmux-git-worktree/). The do-it-yourself route of tmux sessions across git worktrees, plus the CLIs that already automate it (workmux, worktrunk, lazyworktree, tmux-worktree), weighed against what a desktop workspace handles for you.
- [Ferryx and Ghostty](/compare/ghostty/). Not a competition. Ferryx parses terminal output with libghostty-vt, so this page explains how the two projects relate rather than picking a winner.
- [Ferryx vs Tern](/compare/tern/). Tern is a Rust-native terminal workspace from Stencil with native blocks and Luau plugins, in closed beta. The page covers what lives beside the shell, sessions across a reboot, and availability.
- [Ferryx vs GOAT 2](/compare/goat-2/). GOAT 2 runs agents as bots and threads on a Rust host, linked across machines by an encrypted mesh, on nightly builds. The page weighs that against one terminal pane per agent.
- [Ferryx vs Rex](/compare/rex/). Rex is a libghostty terminal with a multiplexer server and open program-status and restart protocols. The page compares a general terminal multiplexer with an agent and worktree workspace.
- [Ferryx vs Doriterm](/compare/doriterm/). Doriterm links every machine you own into an end-to-end encrypted mesh on top of herdr-core. The page covers pairing, who owns the terminals, and licensing.
- [Ferryx vs Zeron](/compare/zeron/). Zeron is a native Rust control plane for agents that runs locally and syncs across devices when you sign in. The page compares its sync model and native mobile apps with Ferryx's relay and terminals.
- [Ferryx vs T3 Code](/compare/t3-code/). T3 Code turns agents into chat threads with a review-to-pull-request flow and phone apps. The page weighs threads against each agent's own terminal UI.
- [Ferryx vs Ovis](/compare/ovis/). Ovis lets you answer agents from a phone, desktop or browser, on top of herdr. The page compares phone-first alerts and chat with a desktop workspace.

One rule across all these pages: no unmeasured performance claims. You'll find licensing, architecture, and workflow facts here, not benchmark numbers.

If you'd rather skip the comparisons and try Ferryx, builds are on the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
