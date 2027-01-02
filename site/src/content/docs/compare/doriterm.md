---
title: "Ferryx vs Doriterm: Two Ways to Reach Your Terminals From Anywhere"
description: Doriterm links your machines through an end-to-end encrypted mesh on top of herdr-core. Compare it with Ferryx on architecture, remote access and licensing.
draft: false
---

[Doriterm](https://github.com/sisyphuslabs/doriterm) puts the shells and coding agents on all of your machines in a browser tab, phone, and desktop app. A host runs beside [herdr-core](https://github.com/herdrdev/herdr-core) on each machine, machines link into an account-free mesh, and sessions are end-to-end encrypted with Noise. It is licensed under AGPL-3.0. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed desktop terminal workspace whose own Rust daemon owns terminals, managed git worktrees, and an expanded security and remote-desktop stack.

Facts as of 2027-01-02: checked on 2027-01-02 against the Doriterm [README](https://github.com/sisyphuslabs/doriterm), its [architecture doc](https://github.com/sisyphuslabs/doriterm/blob/dev/docs/architecture.md), and release [v0.1.193](https://github.com/sisyphuslabs/doriterm/releases/tag/v0.1.193) (2027-01-02). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Doriterm |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and `.deb`, headless `ferryx-cli` (x86_64/arm64), Tauri mobile (store pending) | macOS Apple Silicon and Intel, Windows x64 and arm64, Linux x64 and arm64 AppImage and `.deb`, plus a browser client ([README](https://github.com/sisyphuslabs/doriterm)) |
| Shell & terminal | Tauri v2 UI shell; native `libghostty-vt` FFI + WGPU desktop terminal | Electron desktop app with `libghostty-vt` compiled to WebAssembly ([README](https://github.com/sisyphuslabs/doriterm)) |
| Terminal runtime | Ferryx's own headless Rust PTY daemon with upgrade handover | `herdr-core` (`hc`), installed automatically when missing ([README](https://github.com/sisyphuslabs/doriterm)) |
| Agents | Any CLI agent; status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501, `ferryx-cli agents` & MCP, plus hidden-pane `PaneHost` supervisor | Shells and coding agents grouped as needs you, working, idle, done, or offline ([README](https://github.com/sisyphuslabs/doriterm)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([README](https://github.com/sisyphuslabs/doriterm)) |
| Remote & mobile | Account pairing + E2E Noise IK relay + P2P QUIC; Tauri mobile with native push (store pending); web client retired | Account-free CPace pairing + signed machine mesh; Noise IKpsk2/IK ciphertext relay; browser, installable phone web app, and instant remote Enter confirmation ([README](https://github.com/sisyphuslabs/doriterm), [v0.1.193](https://github.com/sisyphuslabs/doriterm/releases/tag/v0.1.193)) |
| License | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | AGPL-3.0 ([README](https://github.com/sisyphuslabs/doriterm)) |

## Where the two actually differ

**Who owns the terminals.** Doriterm pipes `herdr-core`'s protocol through byte for byte so every `hc` feature works immediately, and its `v0.1.193` releases verify remote Enter delivery and recover multi-machine meshes within seconds. Ferryx owns its own PTY daemon with a 512 KiB replay ring, daemon-to-daemon upgrade handovers, and a native WGPU desktop renderer.

**Pairing and trust.** Doriterm pairs devices with an 8-character CPace code and signed machine membership records with zero accounts required. Ferryx pairs through account sign-in and enrollment codes over Noise IK end-to-end encrypted relays plus opportunistic direct QUIC.

**Workspace scope.** Doriterm stays sharply focused on being an encrypted multi-machine terminal mesh. Ferryx adds managed root-jailed worktrees, on-demand Chromium (CEF) browser tabs with agent automation, a zero-read Agent Vault (`ferryx-vault`), cross-platform P2P remote desktop and computer use (`ferryx-rd`), and a multi-channel supervisor hub.

## What Doriterm does better

Doriterm's account-free CPace pairing and signed machine revocation mesh are an exemplary security design, its browser-accessible phone client requires no app-store install, it verifies remote keystroke delivery immediately (`v0.1.193`), it ships native arm64 desktop builds for Windows and Linux, and its AGPL-3.0 license provides strong copyleft.

## When Doriterm is the better choice

Choose Doriterm if you already use `herdr`, want an account-free encrypted mesh across all your machines (including Windows/Linux ARM64 and mobile browsers), or prefer copyleft AGPL-3.0. Choose Ferryx when you want a native GPU-rendered desktop terminal, managed git worktrees per agent, an agent-drivable Chromium browser, a zero-read Agent Vault, or cross-platform remote desktop and computer use.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
