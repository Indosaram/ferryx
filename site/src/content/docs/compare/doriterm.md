---
title: "Ferryx vs Doriterm: Two Ways to Reach Your Terminals From Anywhere"
description: Doriterm links your machines through an end-to-end encrypted mesh on top of herdr-core. Compare it with Ferryx on architecture, remote access and licensing.
draft: false
---

[Doriterm](https://github.com/sisyphuslabs/doriterm) puts the shells and coding agents on your machines in a browser tab, a phone and a desktop app. A host runs beside [herdr-core](https://github.com/herdrdev/herdr-core) on each machine, the machines link into one mesh, and sessions are end-to-end encrypted with Noise. It is licensed under AGPL-3.0. [Ferryx](https://github.com/Indosaram/ferryx) is a source-available desktop terminal workspace whose own daemon owns the terminals, with a mobile web client and an end-to-end encrypted relay.

Facts as of 2026-12-08: checked on 2026-12-08 against the Doriterm [README](https://github.com/sisyphuslabs/doriterm), its [architecture doc](https://github.com/sisyphuslabs/doriterm/blob/dev/docs/architecture.md), the desktop [package.json](https://github.com/sisyphuslabs/doriterm/blob/dev/apps/desktop/package.json) and release [v0.1.45](https://github.com/sisyphuslabs/doriterm/releases/tag/v0.1.45) (2026-12-08). Ferryx facts are from [v2026.1203.1](https://github.com/Indosaram/ferryx/releases/latest) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site, repository or release notes on that day.

## Availability at a glance

| | Ferryx | Doriterm |
| :--- | :--- | :--- |
| Platforms | macOS arm64 DMG, Windows x64 (Microsoft Store or installer), Linux AppImage and .deb, headless `ferryx-cli` on Linux | macOS Apple silicon and Intel, Windows x64 and arm64, Linux x64 and arm64 AppImage and .deb, plus a web client ([README](https://github.com/sisyphuslabs/doriterm)) |
| Shell | Tauri v2 with the OS webview; terminals parsed by libghostty-vt and drawn by WGPU | Electron desktop app (`electron` 45.2.1 in [package.json](https://github.com/sisyphuslabs/doriterm/blob/dev/apps/desktop/package.json)); libghostty-vt compiled to WebAssembly ([README](https://github.com/sisyphuslabs/doriterm)) |
| Terminal runtime | Ferryx's own Rust PTY daemon | herdr-core (`hc`), installed by the desktop app when missing ([README](https://github.com/sisyphuslabs/doriterm)) |
| Agents | Any CLI agent; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Shells and coding agents, grouped as needs you, working, idle, done or offline ([README](https://github.com/sisyphuslabs/doriterm)) |
| Worktrees | Managed worktrees at `.ferryx-worktrees/<workspace-id>/<slug>`, jailed to the repository root | not stated by the project ([README](https://github.com/sisyphuslabs/doriterm)) |
| Remote and mobile | Authenticated mobile web client; relay traffic end-to-end encrypted, plaintext refused by default | Browser tab, installable phone web app and desktop app; Noise IKpsk2 for the first pairing, then IK; the relay forwards ciphertext ([README](https://github.com/sisyphuslabs/doriterm)) |
| License | Ferryx License, source-available; free for individuals and companies under 50 people and USD 5M revenue | AGPL-3.0 ([README](https://github.com/sisyphuslabs/doriterm)) |

## Where the two actually differ

**Who owns the terminals.** Doriterm's host pipes herdr-core's own protocol through byte for byte, so every `hc` feature works without Doriterm re-implementing it. Ferryx runs its own PTY daemon with a 512 KiB replay buffer per session and a native WGPU renderer.

**Pairing.** Doriterm pairs a client with an 8-character code behind CPace, and machines vouch for each other with signed membership records, so no account is involved. Ferryx pairs through account sign-in and enrollment codes; its relay traffic is end-to-end encrypted with Noise IK.

**Desktop.** Doriterm's desktop app is Electron with a WebAssembly terminal; Ferryx uses the OS webview for its UI and draws terminals natively.

## What Doriterm does better

Doriterm's account-free pairing and signed machine membership are a clean design: one record revokes a machine everywhere, and the relay holds no key that opens a session. Its phone key bar and IME handling are built for typing into a terminal on a phone, and it ships native arm64 builds for Windows and Linux. Its AGPL-3.0 license is OSI open source, which the Ferryx License is not.

## When Doriterm is the better choice

Choose Doriterm if you already use herdr and want every machine you own in one encrypted mesh without an account. Ferryx fits better when you want managed worktrees per agent and a desktop app with a native terminal renderer.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
